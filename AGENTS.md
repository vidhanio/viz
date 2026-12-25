# viz

A persistent terminal workspace for coding agents, for one person. All Blood. [PLAN.md](PLAN.md) has the design and what's next.

- Write Blood, not Rust in Blood's syntax. Read `blood guide list`, then `language`, `style`, `naming`, `effects`, `testing`,
  `concurrency` and `traps` before your first line.
- Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`. See [Already built](#already-built).
- Make it an effect if it leaves the process, can fail or be slow, and a test wants a say in it. Otherwise it is a function.
- Protocol and state logic does no I/O and is tested as plain values. Real processes, sockets and files sit in thin loops around it.
- `pkg/` holds libraries that know nothing about viz (`acp`, `discord`). `src/` is viz.
- Shared client behavior belongs in `src/session`. Keep it independent of terminal APIs, rendering, sockets and clocks.
  `src/screen` owns keys, menus, the editor and cell layout. A desktop view can reuse the same model and `viz.client`.
- Views never name a colour. Ask `ink(v, .Faint)` or `v.theme` for a meaning; `src/screen/theme.blood` maps meanings to Base16
  slots, and `src/theme` is the scheme itself, shared by every client.
- Types say what a value is. An id is a one-field struct with a private value, a name or other checked text has a `parse`
  that can fail, a number with limits is a refinement (`type Hops = u64 where self <= 20`), a status is an enum. Plain `str`
  is for text people or models wrote. Viz's own are in `src/types`. Text becomes a type once, where it enters. Never refine
  a `str`: a failed check can only trap.
- Make nonsense unwritable. Fields that only make sense together are one type (`Turn.ending`, `Timer.repeat`), flags that exclude
  each other are one enum (`Mode`, `Armed`), "nobody" is `None` and never 0 or `""`. Text is parsed where it enters: a bad cron
  line fails the config, a choice nobody offered fails `viz answer`. A row whose columns disagree fails to decode.
- When a second thing looks almost like the first, change the first; don't add a twin. A field that every arm of an enum repeats
  belongs around the enum (`Request.To { thread, ask }`), `XOn { machine }` beside `X` is one `X` with an optional machine, an enum
  with one arm is that arm, and a flag that other fields already tell is a function of them. Fix it when you see it.
- Harnesses differ, and only `src/bridge` may know how. `viz.bridge.Harness` is the one wrapper around `acp.Client`; what comes out of
  it is `viz.bridge.News`, the same for every harness. When some harnesses say a thing as ACP has it and others don't, the
  gap gets a file there that takes ACP's word first and makes the best of the rest, a row in the table atop `harness.blood`, and a
  test that both ways read the same. A name of a harness anywhere else is a mistake.
- Log with `viz.journal.write(.Info, .Turn, "what happened", [fields])`: a fixed sentence, and what varies in fields. Lines written
  while a turn runs get its thread, turn and harness by themselves (`log.With` in `run_turns`); others about a thread name it with
  `viz.journal.THREAD`, or `viz logs ID` can't find them. Never log what people or agents wrote.
- A crash marks a running turn interrupted and the owner retries. Don't build recovery for anything rarer.
- Never touch `~/.local/state/viz` or a running viz.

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
- `blood test` runs wait for each other, however many are started, so the gate's times for them include the wait. Leave it so:
  no `--db` or other changes to how Blood keeps its builds.
- Blood refuses two builds of a workspace at once (`superseded by a newer owner`). `tools/build DIR` builds everything once;
  `BUILT=DIR` hands the result to `tools/tui`. Two agents need two worktrees.

## Fakes

Reach for one before a real process, socket or clock. None of them is Rust.

| Stand-in | Use it for |
|---|---|
| `acp.Script` | The agent's side of ACP, as a pure value. The prompt says what it does: `ask`, `wait-cancel`, `hang`, `crash`, `brief`, `compact`, `shrink`, `run CMD`, `work CMD` |
| `viz.daemon.InMemory(config, seed)` | A whole viz behind `viz.client.Daemon`: the real workspace, with scripts for harnesses. Drive it with `sh("send $id hi")` or the real screen. Provide it twice over one database for a restart |
| `viz.daemon.Links.InMemory(machine, config, seed)` | Another machine's whole viz, with its own database and files, for an `InMemory` to be linked with. `Links.None` is no other machines. `src/daemon/machines_tests.blood` shows how |
| `viz.screen.Tty.Memory(pen)` | The clipboard and `$EDITOR`. The editor adds `pen` to what it is given, and fails when `pen` is empty |
| `viz.run.Scripted` | One turn in memory: the agent's words come late and cut anywhere, by seed |
| `viz.git.Git.Memory(dir)` | Repositories, worktrees and snapshots over `MemFs`. `src/git/effect_tests.blood` holds it and the real Git to one contract; extend that first |
| `tools/fake-agent` | The same script as a process, for `tools/tui` and `src/daemon/ssh_tests.blood` |
| `discord.Town.Memory(scene)` | A Discord with people, bots, channels and breaking connections, behind `InMemory`'s bots. `src/daemon/discord_tests.blood` shows how. `pkg/discord/contract_tests.blood` holds it and the real one to the same promises; extend that first |
| `discord.Client.Memory` | REST calls against `http.StubRoute` values without a network, token or clock |
| `std.sim`, `std.tasks.Tasks.Deterministic`, `std.sys.MemFs`, `sql.sqlite.Memory`, `std.sys.Dns.Memory`, `*.Test`, `*.Fixed` | Clock, scheduler, files, database, names, processes, environment |

A failing seed prints a `blood test --replay` line that repeats it exactly.

## Derives

A derive must save a mistake or four copies, and only connects a type to ordinary functions that do the work.

| Derive | On | Gives |
|---|---|---|
| `viz.types.Id`, `viz.types.Name` | A struct around one `i64`, or one checked `str` | `new` (and `parse`), printing, JSON, SQL and the command line |
| `viz.fault.Faulty` | A service | `Git.Faulty`, `Links.Faulty` and `Daemon.Faulty`, layers that go around another one and fail where `viz.fault.Fate` says: before the call (`Broken.broken`), or after it with the answer lost (`Broken.lost`) |
| `viz.wire.Shape` | `Request`, `Reply`, `Update` | Everything a message can hold, as text. `viz.protocol.dialect()` is its hash: builds that differ refuse each other |
| `acp.Word` | An enum of words ACP defines | `as_str` and JSON, each word spelled like its arm. Unknown ones become `Other` |
| `viz.screen.Bound` | `Command` | The palette and keys. A command without a hint, or with a taken key, doesn't compile |

A caller that sees `viz.client.Error.Lost` must look before it asks again: viz may have done it. `src/screen/unsure.blood` is the pattern.

Every request is decided in `src/workspace`. `begin` returns the answer, or the one thing to do first: ask another machine, or have a
session ready (`src/workspace/step.blood`). A new request is a new arm there, never a branch in a daemon.

The real daemon and the in-memory one only move bytes. They share `beat` and `wrap_up` (`src/daemon/daemon.blood`) for turns, `prepare`
for sessions and `Shelf` (`src/daemon/idle.blood`) for idle ones. A `viz.run.Session` runs whole turns by itself. A session that a thread
has talked in is never given to another thread.

A thread belongs to the machine it runs on, which decides everything about it. Others only list it: whatever they show comes from
that machine (`seen_away`), and whatever they are asked goes there (`relay`). A listing is never listed again by a third machine.

What another machine has to hear is written down before it is said (`src/workspace/away.blood`), so that neither a lost connection nor a
crash forgets it.

Anything done in steps gets the sweep in `src/git/undo_tests.blood`: fail at the first call, then the second, until nothing
fails, and check each time that trying again works and loses nothing.

## Prove it

- Rules with states and orders go in a pure type, explored exhaustively with `verify`. `src/workspace/lane_tests.blood` is the
  pattern: the model's `step` calls the real functions, `check` pushes `verify.FailureId.invariant("state", .Custom(rule))`,
  and the test ends in `.try_explore(..).verdict.assert_proved()`.
- Plant a bug and assert the check catches it (`assert_violated()`). A check that has never failed proves nothing.
- What must happen in the end is a `verify.Temporal` property: `lane_tests.blood` proves that whatever waits is sent or taken back.
- Linear types for anything that must be released, `requires`/`ensures` for contracts, property tests for parsers,
  `Tasks.Deterministic` with `SimClock` for time and races.

## Already built

| Need | Use |
|---|---|
| Reading a patch | `diff.patch_rows`; `viz.git.Trail` tells what a turn changed |
| Anything from Git | The `viz.git.Git` service, named by what viz wants and not by Git's commands |
| What a tool call does, whichever harness made it | `src/bridge/tools.blood`: add names and input keys to its tables, and what the harness really sent to `tools_tests.blood` |
| Splitting a stream of JSON values | `std.json.Framer` |
| Backoff, jitter, retries, cron | `schedule`; time zones in `time` |
| Reading a repository | `git` (read-only; run the program for `worktree add` and `remove`) |
| Local server, live events, clients | `http` over a Unix socket with `SseHub`; `src/daemon/` is the pattern. `HttpStream` for clients (read, not yet tried here) |
| Terminal UI, Markdown, pickers, diffs, highlighting | `tui`, `md`, `tui.filter_commands` in `src/screen`. Also available are `diff` and `syntax` |
| Command line | `@derive(cli.Command)` |
| Another machine's viz | The `viz.daemon.Links` service, only from the daemon: clients talk to the viz next door and nobody else. What may be asked of a thread there, and what silence means, is `viz.away` |
| Logging | `viz.journal` over the `log` package. `log.Ring` catches lines in a test |
| Secrets | `std.Redacted` |

## Pitfalls we hit

Blood 0.0.22. Delete an entry once an upgrade fixes it.

**Files and packages**
- A source file named `workspace.blood` or `package.blood` is taken for a manifest and silently skipped, errors and all.
- A second `main` in one package is refused with `unsupported generics`. Give it its own package, like `tools/fake-agent`.
- `hands 'x' the capability 'Clock' it may not reach`: `x` needs `caps` in its own `package.blood`, not only on the `Dep`.
- A direct dependency's capabilities go on its `Dep`; only indirect ones take a `Grant`.

**Language**
- `"$name"` interpolates in every ordinary string. Use `r#"..."#` for JSON and shell. There is no `+` on strings.
- `BorrowedWrite` from `blood test`, not from `check`: a payload bound in the same condition as a later `is .Some(x)` was used.
  Move the second half into a function.
- `totality_violation` at an `ensures`: what it calls builds a string, and `"$x"` may not run there. Compare slices instead.
- `catch` arms name the whole error, `Error.Busy`, not `.Busy`. With several error types, name the others before a final `e =>`.
- `LenderKilled` from `blood test`, not from `check`: a list comprehension made values that borrow from what it walks. Fill a `Vec` in an
  indexed loop, as `viz.journal.write` does.
- Match arms on one line are separated by commas.
- A `priv` method stays in its file, and a `priv` type's methods can't be called from sibling files. Leave both bare to share
  them within the namespace.
- `Vec.pop`, `remove` and `swap_remove` can fail: they need `?` or `??`.
- A `Vec` of linear values needs `defer items.drain_with { move item => ... }`.
- `Bytes.consume` moves the rest of the buffer, so call it once per read, not once per line.
- `std.os.args()` leaves out the program name. Wall time is `std.sys.Clock.wall().ns`; there is no `println`.

- `@cli.Command(...)` silently ignores a setting it doesn't know. Check spelling against `std/cli`, and run the command.

- Closures are second-class: none can be stored in a `let`, and one that itself takes a closure to `Shared.with_mutex` may
  have to move into a named `fn`.
- `[T]` and fixed arrays have no `contains` or `push`; take a `Vec<T>`. A `Vec` can't change while it is iterated.
- A local named like a package (`discord`) hides the package.
- Ids and names derive `Id` or `Name`, never `Show`: that one prints `ThreadId { raw: 3 }`, and nothing warns you when it ends
  up in a message.
- `sql"..$x.."` needs `sql.Param` as well as `sql.ToVal` for a type of our own.
- A deriver only names what its `@deriver(uses: ..)` lists, and `outputs` lists what it writes besides its own trait. A layer it
  writes can't keep state; take that from another service, as `Faulty` does from `Fate`.
- A constructor for values known to be good uses `requires` (traps); `parse` is for text from outside (fails).

- A derive that fails with `encode: malformed at N` built something the plan can't hold. A tuple arm needs
  `std.meta.positional_variant`, and a type the target mentions already can't be pushed again.

**Tasks**
- A test can't run its stories side by side: a parallel closure may not provide a layer like `sql.sqlite.Memory`, nor `assert`.
- A signal ends the process if any thread was started before `Signals.open`. Open it first.
- `fork` only borrows, only `Shareable` values, and only from things that outlive the scope. Data made inside a loop can't
  enter a task: send it through a `Channel` the task already borrows.
- Bare channels and wakers can be captured. A linear struct wrapping them was refused.
- Tasks can't read the live environment (`worker_violation` about an `extern service`). Provide `std.sys.Env.Fixed` with a
  `snapshot()` around them.
- A `fork` body may raise at most one error type.
- `reading from an uninitialized or already-moved slot` at a `fork`, from `blood build` only (`check` passes): one scope had
  three other `fork` sites and this one captured something. Fork from one place, as `viz.daemon.serve` does: each task takes a
  `Duty` from a channel.
- Cancelling a native task doesn't wake it from `Clock.sleep`, whatever `blood guide concurrency` says. Wait on a `WaitFlag` that
  closing sets.
- Only `shareable` services reach an `http.WorkerHandler`, and `sql.Db` isn't one. `src/daemon/clerks.blood` passes requests to
  tasks that can. Its `Job` carries a `Sink`, and dropping the last `Sink` of a channel wakes whoever waits on it.
- A sweep over failures keeps one seed for all of them. With another seed each time the story changes, and calls are skipped.
- A function that only `needs` a service can't fork a task that calls it, unless the service is `shareable`, and then all its
  layer needs must be too. Fork where the layer is provided.
- A test that waits on a channel without `Tasks = std.tasks.PoolTasks` runs in Blood's simulator, and `--asan` and `--tsan` refuse it.
- `wait_any` polls every millisecond when a descriptor is in the list. `Poller.waker` wakes a poller with no polling.
- `IoChild` lends no descriptor, so a run reads its harness in 20 ms slices.

**Services, layers and `http`**
- A layer keeps mutable state in a `std.sync.Mutex`, even a linear one, with `into_inner` in its `defer` (`src/git/memory.blood`).
- `cannot provide layer X in a non-entry function`: X needs a service provided in that same function. Provide that one from
  the test or `main` instead.
- A `204` answer with a `Content-Length` is refused as malformed. The client is right.
- Share state between tasks and request handlers with a service whose layer owns a `Shared<Mutex<..>>` (`src/daemon/desk.blood`).
  `sql.Db`, `SseHub` and `ServerHandle` all work from many tasks inside it.
- A layer's `let` or `defer` is one plain call: a nested call, an operator, a block or a written type argument is refused with
  `layer_step`. Put the work in a function. Its `let` needs a written type.
- `SseHub.publish` doesn't wake the server; call `ServerHandle.wake()` after it.
- `SseHub` silently drops frames for a client more than 256 behind. Number frames with `id` so clients can tell.
- `BoundServer.run*` also needs `Ticker`, `WorkerLane` and `PipeLane`; provide their `.None` layers.
- A handler can't start a task that outlives it. Long-lived tasks take work from a `Channel` the layer owns.
- `linear_not_consumed` for a value that has a `defer` means some path skips it, often a `catch` or `assert` deep inside.
  Move the failing call into its own function.
- `package.lock: official dependency .. cannot be verified` from every command: run `blood pkg fetch`.
- `std.sys.argv_command` drops stdout, which then reads as `""`. Set `.stdout = .Capture` to keep it.
- `std.os.lock_file` needs the `.Ffi` capability. viz tries to connect to the socket instead.
- `log.Stderr` wraps another `std.Log`; provide `std.Log.Null` around it.

**SQLite**
- A package cannot implement `sql.FromVal` for another package’s type (`orphan_impl`). Wrap it locally like
  `viz.store.Session` to keep the protocol package independent of SQL.
- `check` can't see a mistake in a query; test every one.
- FTS5 `MATCH` takes only quoted words, `AND` and a trailing `*`; quote what people type. FTS tables can't be `UPDATE`d:
  delete and insert.
- `bm25()` and `rank` don't work. Order search results by time.
- `sql.migrate` doesn't understand `CREATE TRIGGER` bodies (read in its README).

**Terminal**
- `blood test -k "screen "` runs the headless resize and input tests with `tui.TestApp` in `src/screen/view_tests.blood`.
- `terminal.caps_from_env()` honours `NO_COLOR`. A monochrome capture can mean the calling shell exported it.
- `tui.run` can call draw repeatedly to settle layout. Keep socket requests out of draw. Send to the channel
  before calling `Waker.wake()`, then close the channel before cancelling a listener blocked on a send.
- Never read text back from something drawn. `src/screen/markdown.blood` builds rows from `md.parse_events`; `md.to_ansi` cuts table
  cells and hides where lines wrapped. A `Line` keeps what is only drawn (`lead`) and what wrapping dropped (`gap`), so that copying
  gives the text as written.
- `tui.TextInputState` has no selection and hides its caret. `src/screen/editor.blood` does both over `ui.doc`. A click is traced to
  text through the `Pane`s that `draw` leaves behind; `src/screen/mouse_tests.blood` finds words on the real frame to check them.
- The `preview` prompt in `acp.Script` emits a plan, tool, reply and context update.

**Toolchain**
- The flake builds with the Blood release that `package.lock` pins, from
  [grisetio/blood-nix](https://github.com/grisetio/blood-nix), and reads the packages from the lock. To move to another release:
  `nix flake update blood-nix`, `nix run github:grisetio/blood-nix -- pkg update`, then `nix flake check` for the package and the
  installed daemon.

### Tests

- Unset inherited `VIZ_CONFIG` and `VIZ_THREAD` before testing. Give each test a private `VIZ_DIR`; `viz` on the `PATH` may be the installed Rust one.
- A test that takes `(seed: u64)` is a seeded test, the only kind `blood test --seeds N` runs; it runs once per seed.
- Under `--asan`, any test with real `PoolTasks` reports one 73,728-byte leak per worker. That is Blood's pool, which
  `tools/gate --deep` suppresses by name; it needs `llvm-symbolizer`.
- Try real agents outside `/tmp`: DeepSeek's sandbox hides it, and with it viz's socket and program.
