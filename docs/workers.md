# Session workers: implementation plan

Status: plan for P1 of [durable work](durability.md). It turns that design into a sequence of
landable commits. Read the design first; this document only adds the concrete seams, the
vocabulary, and the order of work.

## The seam

The daemon already talks to a live harness through one type, `viz_acp::Session`, with a small
surface:

| Daemon call | Where |
|---|---|
| `Session::open(harnesses, config, setup, operation, env, ClientEvents)` | `workspace/sessions.rs` (`open_session`) |
| `restore`, `configure`, `set_title`, `snapshot`, `watch` | `sessions.rs`, `worker.rs` |
| `prompt(Prompt, publish)` and `follow(Follow, publish)` | `workspace/runtime.rs` |
| `has_idle_updates`, `is_alive`, `is_restorable`, `fell_back`, `id` | `runtime.rs`, `sessions.rs` |
| `close`, `disconnect`, `closed` | `sessions.rs`, `worker.rs` |
| `ClientEvents { requests, terminals: Local }` | `workspace/requests.rs` (`client_events`, `serve`) |

Everything below that line (the ACP connection, both request id spaces, `initialize` state, the
terminal host, the transcript fold, batching and quiet-window timers) is already inside `Session`.
So the worker is **a process that owns one `Session`**, and the daemon gets a `WorkerSession`
handle with the same surface. Nothing in the fold, the terminal host, or the turn loop has to be
re-expressed as events: terminal output and timer decisions reach the daemon the way they do today,
already folded into transcript output.

This replaces the W8 prototype's ACP-level vocabulary (`TerminalCreated`, `TimerDecision`,
`PromptResponse` with raw JSON payloads) with typed, session-level events.

## Step 0: make the publish callback a pure sink (viz-acp, lands alone)

Today `publish` returns `Patched`: the store tells the turn loop which tool calls opened by an
*earlier* turn are still open (`drive.rs` `open.update(patched)`, used only for
`turn.after_publish(has_open_tools)`). A worker must make that decision without asking the daemon,
or a turn stalls whenever the daemon is away.

Move the cross-turn open-tool set into `session::State`: the fold already sees every tool call and
patch for the session's lifetime. `prompt`/`follow` take `FnMut(Batch) -> Fut<Output = Result<(), E>>`.
`runtime::publish` stops returning patches. This is a behavior-preserving refactor that lands on its
own and removes the only daemon→turn feedback.

## Worker vocabulary

All types live in `viz-worker`, use viz_protocol/viz_acp types directly (no `Json` payloads), and
ride viz-rpc on a private Unix socket.

**Requests (daemon → worker, with a reply).** Each is idempotent by a key the daemon already has:

| Request | Key | Reply |
|---|---|---|
| `worker.hello { protocol }` | — | generation, protocol, session id once open |
| `worker.open { config, setup, operation, env, desired, selection, default_model }` | generation (one open per worker) | `Opened { id, fell_back, restorable, desired, snapshot }` |
| `worker.attach { cursor }` | — | then the event stream (below) from `cursor` |
| `worker.ack { cursor }` | — | the spool deletes events ≤ cursor |
| `worker.prompt { run, turn, prompt, handoff, cwd, attachments }` | `run` | `Accepted` or `AlreadyAccepted` |
| `worker.follow { run, turn }` | `run` | same |
| `worker.cancel { run }`, `worker.steer { run }` | `run` | `Ok` (no-op once the turn ended) |
| `worker.answer { request, answer }` | `request` (`HarnessRequestId`) | `Delivered` or `Gone` |
| `worker.configure { option, value, desired }`, `worker.set_title { title }` | — | the call's result; not spooled |
| `worker.close { mode: Graceful \| Kill }` | — | the worker drains the spool, then exits |

There is no general operation ledger: run ids and request ids already identify every keyed
command, and the worker only needs `HashMap<RunId, TurnState>` plus its open requests (both
persisted in the spool so a replayed command after a worker-side crash is recognized).

**Events (worker → daemon, spooled, `(generation, seq)`).**

| Event | Daemon effect, committed with the cursor in one transaction |
|---|---|
| `TurnStarted { run }` | none beyond the cursor (the run row was claimed before `worker.prompt`) |
| `Published { run, entries, live, snapshot }` | today's `runtime::publish` |
| `RequestOpened { run, request, body }` | today's `requests::serve` insert, minus the waiter |
| `RequestClosed { request, outcome: Answered \| Withdrawn }` | settle the question row if still pending |
| `TurnEnded { run, outcome: Result<Outcome, RunError> }` | today's `runtime::finish` settlement (W5's first-commit-wins applies) |
| `IdleOutput` | wake the thread so the driver can claim an unprompted run and send `worker.follow` |
| `SnapshotChanged { snapshot }` | `persist_snapshot` |
| `SessionClosed { reason, restorable }` | mark the generation exited; the driver reopens on demand |

`live` previews are not spooled; they are sent as volatile notifications tagged with the cursor
they extend, as subscriptions already do.

## Spool durability

The spool exists for one case: the worker (and with it the harness) dies while the daemon is away
or slow, and output it already produced must still be ingested. A process crash is the only failure
it has to survive; a power loss kills the worker anyway and takes the recovery path. So the spool
uses WAL with `synchronous=NORMAL` (crash-safe, no fsync per batch). The daemon's projection keeps
`synchronous=FULL`, and the worker deletes events only after an acknowledged cursor whose commit
is synced. This removes most of the per-event cost the W8 prototype paid.

## Daemon changes, by file

- `crates/viz/src/main.rs`: hidden `viz worker --generation N --state-dir D` subcommand. It binds
  the socket, `sd_notify`s READY once listening (systemd placement), receives the launch context
  over `worker.open` (environment and secrets never on the command line), and serves until closed.
- `crates/viz-worker`: spool (W8, fixed), the vocabulary above, the server loop that owns the
  `Session`, and `WorkerSession`, the daemon-side client handle mirroring the `Session` surface.
- `workspace/generations.rs`, `decisions/generations.rs`, `placement.rs` (W9): launch intent before
  spawn, unit and socket names derived from `(environment, generation)`, reconciliation states.
  Add `cursor` to the generation row; it is the only per-worker daemon state.
- `workspace/sessions.rs`: `SessionSlot.current` holds a `WorkerSession`. `open_session` commits a
  launch intent, places the worker, sends `worker.open`, and persists the binding exactly as now.
- `workspace/runtime.rs`: `prompt`/`continue_idle` send `worker.prompt`/`worker.follow` and then
  consume events until `TurnEnded`, calling the existing `publish`/`finish` with the cursor added to
  their transactions. `interpret`'s cancel/steer becomes `worker.cancel`/`worker.steer`.
- `workspace/requests.rs`: `client_events` and `serve` go away. Questions arrive as
  `RequestOpened`; `answer` keeps 82cfffd's commit-then-deliver shape but delivers through
  `worker.answer` from the post-commit hook. The in-memory waiter map is replaced by the request
  row plus the worker generation.
- `workspace/runs.rs` `recover`: only runs whose generation is **confirmed dead** are interrupted,
  and only their questions are withdrawn. Runs on a live or starting generation stay `running`.
- `workspace/worker.rs` (the per-thread driver, to be renamed `thread_driver.rs` to stop the name
  clash): on startup, a thread with a live generation re-attaches from its cursor and resumes
  consuming the in-flight turn instead of claiming a new one.
- `daemon.rs`/`server.rs`: SIGTERM detaches (workers keep running under systemd placement);
  `viz server stop --drain` waits for active turns and closes workers, `--kill` closes them now.
- `viz-acp`: `Harnesses` and `Session` are constructed only inside the worker. Disposable probes
  (`catalog`, `refresh`, `with_agent`, `saved_sessions`, `load_history`, `housekeep`) stay in the
  daemon: they have no continuity requirement.

## Startup order

1. Open SQLite, run migrations.
2. Reconcile generations (W9): classify each non-terminal generation as live, starting,
   unreachable, incompatible, or confirmed dead. Attach to live ones and **drain their spools**
   through the normal ingestion path, so a turn that ended during the outage settles normally.
3. `runs::recover` for runs on confirmed-dead generations only.
4. Worktree release, admission, and the normal driver start.

An unreachable or starting generation blocks a replacement for its thread until it resolves or the
user stops it.

## Placement

- **systemd** when the daemon itself runs in a systemd user unit (`INVOCATION_ID` is set and
  `systemd-run --user` works): `systemd-run --user --unit viz-worker-<env>-<gen> -p Type=notify
  -p Restart=no -p KillMode=control-group -p MemoryHigh=… -p MemoryMax=…` with the Nix wrapper as the
  executable. No configuration knob: a daemon under systemd places workers under systemd.
- **local child** otherwise: same `viz worker` process, spawned directly, without `NOTIFY_SOCKET`.

## Upgrades

New workers start from the new executable; old workers keep running their own. The worker protocol
is versioned in `worker.hello`. Keep it small so it rarely changes. When it does, the new daemon
treats old-protocol workers as **incompatible**: it does not talk to them, shows their threads as
"running an older viz, finish or stop it", and offers `viz server stop --kill` for them. Their runs
take the recovery path once they exit. Supporting several live protocol versions in one daemon
is rejected: it is permanent compatibility code for a single-user tool.

The worker's closure is GC-rooted by an indirect root per generation
(`$XDG_STATE_HOME/viz/<env>/gcroots/<gen>` registered under `/nix/var/nix/gcroots/per-user`),
removed when the generation is marked exited.

## Commits, each landable with main working

1. `refactor(acp)`: step 0, publish is a pure sink.
2. `feat(worker)`: viz-worker spool and channel (W8 with review fixes), plus viz-rpc's client
   notification stream if needed. No daemon caller yet.
3. `feat(server)`: generations table, placement, reconciliation scaffolding (W9). No caller yet
   beyond `viz server stop`.
4. `feat(worker)`: `viz worker` hosts a `Session`; `WorkerSession` client; vocabulary above; unit
   tests against the echo fixture through a real worker process.
5. `feat(server)!`: sessions open through workers (local placement first). Prompt, follow,
   publish, finish, and questions go through events with cursors. Delete `client_events`/`serve`,
   in-process `Session` use, and the waiter map. The whole acp_smoke suite must pass unchanged on
   local placement; this is the big switch.
6. `feat(server)`: startup adoption and spool drain before `runs::recover`; SIGTERM detaches.
   Smoke test: kill the daemon (not the worker) mid-turn with a pending question, restart, answer,
   and the run completes with one `initialize` (the fixture counts) and identical history.
7. `feat(server)`: systemd placement, memory limits, GC roots, `--drain/--kill`.
8. `test`: `scripts/test-workers-systemd` runs an isolated daemon in a transient user unit
   (unique unit names, sandbox state, never the real daemon), starts a turn with a pending question
   and a host terminal, `systemctl --user restart`s the daemon unit, and asserts the same worker
   unit and harness PID, a single `initialize`, a usable question and terminal, and a normal
   settlement. It stops every unit it started.

## Decisions for the owner

1. **Local placement survives the daemon or not.** Recommendation: a local worker is spawned in
   its own session (`setsid`) so it *does* survive a daemon restart and is adopted the same way.
   That makes adoption testable in the normal smoke suite without systemd, at the cost of possible
   orphans when the daemon never comes back (no cgroup cleanup, no memory limits). The alternative
   (`PR_SET_PDEATHSIG`) gives non-systemd setups only the recovery contract and leaves adoption
   covered only by the systemd script.
2. **Incompatible workers after an upgrade** are stopped by the user (recommended above) rather
   than supported by the new daemon.
3. **Memory limits** per worker unit: start with `MemoryHigh=4G`, `MemoryMax=6G` as constants;
   revisit if a harness needs more.
