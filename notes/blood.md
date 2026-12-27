# Pitfalls of Blood we hit

Search this when Blood refuses something or behaves strangely.

Blood 0.0.22. Delete an entry once an upgrade fixes it.

**Files and packages**
- A source file named `workspace.blood` or `package.blood` is taken for a manifest and silently skipped, errors and all.
- A second `main` in one package is refused with `unsupported generics`. Give it its own package, like `tools/fake-agent`.
- `hands 'x' the capability 'Clock' it may not reach`: `x` needs `caps` in its own `package.blood`, not only on the `Dep`.
- A direct dependency's capabilities go on its `Dep`; only indirect ones take a `Grant`.

**Language**
- `"$name"` interpolates in every ordinary string, and `$$` is one `$`. Use `r#"..."#` for JSON and shell. There is no `+` on strings.
- `BorrowedWrite` from `blood test`, not from `check`: a payload bound in the same condition as a later `is .Some(x)` was used.
  Move the second half into a function.
- `totality_violation` at an `ensures`: what it calls builds a string, and `"$x"` may not run there. Compare slices instead.
- `catch` arms name the whole error, `Error.Busy`, not `.Busy`. With several error types, name the others before a final `e =>`.
- `LenderKilled` from `blood test`, not from `check`: a list comprehension made values that borrow from what it walks. Fill a `Vec` in an
  indexed loop, as `viz.journal.write` does.
- Match arms on one line are separated by commas.
- What `match` binds is a copy, so a value in an enum can't be changed in its place. Take the enum apart with `match move`, change the
  value and put it back, as `Harness.on` does.
- A derived `std.Json` needs a written default on a field whose own type may be absent (`= .Keep`), and `omit_empty` only knows
  `Option`, `str`, `Vec` and `Map`.
- `try f()` is a `Result`, and `??` doesn't take one. Write `f() ?? other`.
- `Vec.append` is called `append_move`, `append_cloned` or `append_copy`.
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
- A layer keeps mutable state in a `std.sync.Mutex`, even a linear one, with `into_inner` in its `defer` (`src/git/memory_tests.blood`).
- `cannot provide layer X in a non-entry function`: X needs a service provided in that same function. Provide that one from
  the test or `main` instead.
- A route of `http` with a `:param` never gets to the worker lane, whatever its `BodyPlan`: the exchange itself has to answer. One that
  ends in `*rest` does. `HttpStream` reads bodies up to 8 MiB unless `StreamConfig.max_body_bytes` says more; the request's own limit
  can only lower that.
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
- `Error.Usage` from an `INSERT .. VALUES` that is sound SQL: a parameter in a subquery among its values isn't counted. Ask for that
  value first.
- FTS5 `MATCH` takes only quoted words, `AND` and a trailing `*`; quote what people type. FTS tables can't be `UPDATE`d:
  delete and insert.
- `bm25()` and `rank` don't work. Order search results by time.
- `sql.migrate` doesn't understand `CREATE TRIGGER` bodies (read in its README).

**Terminal**
- `blood test -k "screen "` runs the headless E2E screen tests with `tui.TestApp` in `src/screen/world_tests.blood`.
- `terminal.caps_from_env()` honours `NO_COLOR`. A monochrome capture can mean the calling shell exported it.
- `tui.run` can call draw repeatedly to settle layout. Keep socket requests out of draw. Send to the channel
  before calling `Waker.wake()`, then close the channel before cancelling a listener blocked on a send.
- Never read text back from something drawn. `src/screen/markdown.blood` builds rows from `md.parse_events`; `md.to_ansi` cuts table
  cells and hides where lines wrapped. A `Line` keeps what is only drawn (`lead`) and what wrapping dropped (`gap`), so that copying
  gives the text as written.
- `tui.TextInputState` has no selection and hides its caret. `src/screen/editor.blood` does both over `ui.doc`. A click is traced to
  text through the `Pane`s that `draw` leaves behind.
- The `preview` prompt in `acp.Script` emits a plan, tool, reply and context update.

**Toolchain**
- The flake builds with the Blood release that `package.lock` pins, from
  [grisetio/blood-nix](https://github.com/grisetio/blood-nix), and reads the packages from the lock. To move to another release:
  `nix flake update blood-nix`, `nix run github:grisetio/blood-nix -- pkg update`, then `nix flake check` for the package and the
  installed daemon.
