# Durable work

Status: proposal, revised after design review. It replaces the in-flight Task B (atomic settlement
and ACP intake) and absorbs the durable parts of Tasks C (run-scoped delegation cancel) and D
(submission receipts).

## The promise

viz is where you hand off work to agents. The product promise is:

> Work you delegate is never lost, never silently stalls, and always ends up in front of you, either
> finished for review or with the one decision it needs from you.

The guarantees differ by what failed, and the design keeps them separate:

| Event | Contract |
|---|---|
| viz daemon restart, crash, or upgrade | **Continuity.** The same live harness turn keeps running, its pending question stays answerable, and it settles exactly once. Clients and peers resume. |
| Provider rate limit, overload, network failure before execution | **Retried.** Classified, scheduled, and admitted against capacity. |
| Worker or harness death, OOM, user-manager stop, reboot | **Recovery with explicit uncertainty.** The logical task survives. A linked recovery attempt restores context and shows what was confirmed and what may or may not have happened. It continues automatically only where its recovery policy allows. |
| Auth failure, exhausted quota, refused prompt, ambiguous outcome | **Surfaced as an action**, not buried as a failed run. |

Two rules underlie every row:

- **SQLite is the authority** for accepted work, decisions, and committed history. Everything else is
  a cache, a spool, or evidence.
- **Absence of evidence is not evidence of absence.** A prompt with no output may still have run a
  tool. viz never infers that something did not execute because nothing was observed.

## Why work is lost today

Research reports R1–R5 (kept with the planning thread) and a design review established:

1. **The daemon is the parent of every harness.** Harnesses run with piped stdio,
   `process_group(0)`, and `kill_on_drop` (`crates/viz-acp/src/process.rs:155-177`), and are killed
   before workers drain (`workspace/worker.rs:311-327`). The daemon's unit kills its cgroup on stop.
2. **Idle eviction destroys background work.** `IDLE_SESSION` (10 minutes,
   `workspace/worker.rs:40`) closes any restorable harness without a turn in flight. Harnesses now
   work between turns (Claude Code background shells and monitors), and viz cannot see that work.
   This repeatedly killed the orchestrating agent's own supervisors while this document was written.
3. **The ACP client lives in the daemon.** `Client::start_with_env` owns the connection, host
   terminals and `initialize` state (`viz-acp/src/client.rs:58`). Turns install process-local routing
   hooks (`session/drive.rs:224`), and request ids are per-process (`connection.rs:432`). None of it
   can be rebuilt from outside the process.
4. **Commit boundaries are in the wrong places.** The final transcript batch and settlement are
   separate transactions. An answer is sent to the harness inside the write closure before commit
   (`workspace/requests.rs:195`). `finish` samples the in-memory stop signal before its settlement
   transaction (`workspace/runtime.rs:121`).
5. **Recovery is giving up.** `runs::recover` marks every running run interrupted and withdraws every
   question (`workspace/runs.rs:543`). Setup failures leave a `setup_failed` flag nothing clears.
6. **Errors are flattened.** `RunErrorKind` is `General | UsageLimit | Auth`. The structured
   `errorKind`, `rateLimit.resetsAt` and `codexErrorInfo` that the installed Claude and Codex adapters
   send are discarded, and every transport close becomes a harness crash (`viz-acp/src/failure.rs:30`).
7. **Waiting is a shell process.** A parent waiting on a child runs `viz agent wait` inside its turn
   (`crates/viz/src/cli.rs:562`). It dies with the parent's harness. Delegation settlement relists
   the parent without making it runnable in the same transaction (`workspace/delegations.rs:369`).
8. **Not every boundary is idempotent.** Answers and cancellations have no receipts,
   `launch_requests` is global, and several CLI paths mint a fresh key per invocation.

## Architecture

### Per-session workers own live execution

Each live ACP session runs in its own **worker process** (`viz worker`, a hidden subcommand), not in
the daemon:

- The worker reuses `viz-acp` unchanged in spirit. It owns the harness child (as its direct parent:
  `agy` exits when `getppid()` changes and every adapter exits on stdin EOF), the live ACP
  connection, negotiated capabilities, pending requests in both directions, the transcript fold,
  timers, and the terminal host.
- The daemon keeps scheduling, admission, authorization, SQLite, and canonical history.
- The worker exposes a versioned **semantic event stream** and **keyed commands** over a private Unix
  socket. Attach resumes the stream from a cursor; it never re-runs `initialize`, `session/load`, or
  `session/resume` on the live connection.
- While the daemon is away, a turn keeps progressing until it needs a daemon-owned decision (a
  question answer, an authorization). That request waits in the worker and survives.

Rejected: a byte-pump shim that only logs stdio. It keeps the process but strands the ACP client:
pending routing, id spaces in both directions, and in-flight terminal state cannot be reconstructed
from bytes. Also rejected: one per-environment supervisor owning every session, whose crash would
take down every live conversation and which would still need per-session resource isolation.

### Execution events and the spool

The worker emits events with identity `(worker generation, seq)`: transcript entries and patches,
request opened/withdrawn/answered, terminal created/output/exited, timer decisions (quiet-window and
coalescing outcomes are decided once, in the worker, and recorded), turn boundaries, prompt response,
and failure. Because the fold runs in the worker, replay never re-derives decisions from timestamps.

- The worker appends events to a **spool**: length-prefixed, checksummed frames, private permissions,
  bounded per worker and per environment, with space reserved for failure reporting. A torn tail is
  quarantined; an interior gap becomes a visible interruption.
- The daemon commits each **contiguous prefix** of a worker's events, their effects, and the cursor
  in one SQLite transaction. Event identity makes ingestion idempotent across reattaches.
- The worker deletes spool segments only after the daemon acknowledges a cursor whose commit is
  synced (see durability levels below).
- ACP progress is decoupled from publication. The worker keeps reading the harness and serving
  control and host callbacks while the daemon is slow or absent; the spool, not the stdout pipe,
  absorbs bursts. This replaces Task B's head-of-line fix.
- Live previews ahead of the committed cursor stay volatile and name the cursor they extend, as
  Task A established for subscriptions.

### Outbound operations are keyed, and delivery is tracked honestly

Every command the daemon sends (prompt, answer, cancel, stop, terminal kill) carries a stable
operation key. The worker has one serialized writer per harness and records each operation as
**accepted → written to the pipe → response observed → outcome**, or **unknown** when a crash
leaves it ambiguous.

- The worker deduplicates retries of the same key across daemon attaches.
- A partially written frame retires that ACP stream unless the same writer can continue from the
  exact byte position.
- A prompt is resent automatically only when delivery was ruled out (never accepted by the worker,
  or never written), or when the adapter explicitly rejected it before execution. Otherwise the
  attempt becomes `unknown` and goes to reconciliation.

### Questions, terminals and stop

- **Questions.** A question has a stable id bound to its worker generation and request occurrence
  (ACP ids can repeat across directions and generations). The answer receipt and a reply-outbox
  entry commit together. On attach, the outbox is reconciled against the worker's request: delivered,
  withdrawn, or completed. `runs::recover` no longer withdraws questions whose worker is alive.
- **Terminals.** `terminal/create` is deduplicated by request occurrence and returns the original
  terminal id and result. Output, exit, kill, and release belong to that terminal generation and are
  events in the stream.
- **Stop.** The **first SQLite commit** wins: either the stop intent for this exact attempt, or the
  settlement that ingests the prompt response. A response already in the spool can lose to a stop
  that committed first. The response is kept as evidence. A winning stop is re-delivered until
  execution ends or becomes unconfirmable, and the attempt keeps its execution slot until then. Later
  output never reclassifies the run or triggers recovery.

### Worker lifecycle and placement

- **Generations.** Before spawning, the daemon commits a launch intent with a new worker generation.
  Spawning is idempotent by generation. Worker metadata and sockets are discovery aids that must
  match a recorded generation and workspace.
- **Startup reconciliation** runs before any cleanup, worktree release, reconfiguration, or admission.
  Every recorded generation is classified as **live**, **starting**, **unreachable**,
  **incompatible**, or **confirmed dead**. Spools are drained first, so a worker that finished during
  the outage settles its run normally instead of being marked interrupted. Checkout occupancy and
  capacity reservations held by surviving workers are restored. An unresolved generation blocks any
  replacement until it is reconciled or deliberately fenced and stopped.
- **Linux placement.** Each worker is a sibling transient user service (`systemd-run --user`,
  `Type=exec`, `Restart=no`, unit-wide cleanup), with a readiness handshake on its socket. Launch
  context and secrets go over the control channel, not the command line. A disposable test on this
  machine confirmed a sibling transient service survives the stop of the service that launched it.
  Surviving logout requires linger, which is currently off (`Linger=no`). Enable it declaratively in
  the vidhanix flake. User-manager stop, reboot, and host loss take the recovery path.
- **Upgrades.** SIGTERM means detach: the daemon exits and workers keep running. Stopping work is
  explicit (`viz server stop --drain | --kill`). New workers use the new executable (through the Nix
  wrapper, so `PATH` setup is kept). Old workers drain and exit. Their exact closure, including
  adapter files, is GC-rooted until they exit, including across a second consecutive upgrade. The
  daemon supports every still-live worker protocol version, or drains incompatible workers before
  upgrading.
- **macOS and unmanaged Linux** need a tested supervisor before they get the continuity contract.
  `setsid` alone gives no logout, cgroup, or orphan-cleanup guarantee. Until then they get the
  recovery contract.

### Idle eviction

Implicit eviction is **off by default**. A harness may be closed when idle only if its configuration
opts in, and even then live descendants, open host terminals, or a pending request veto it. A
process-group or cgroup scan is a veto, never proof of quiescence: it races fresh forks and misses
descendants that call `setsid`. An idle worker costs a few megabytes; memory pressure, not a timer, is
the reason to reclaim one.

## Runs, attempts, and recovery

A **logical task** (the user's or parent's intent) has one or more **attempts**. Each attempt
records independently:

- **failure reason**: transient, rate-limited (with reset time), quota exhausted, auth/policy,
  context exhausted, refused, invalid, harness or worker lost;
- **execution certainty**: not delivered, delivered with no effect possible (adapter rejected it
  pre-execution), possibly executed, completed;
- **attempt count** and **retry eligibility**, with one persisted retry decision per attempt, made in
  the settlement transaction so a crash neither drops nor duplicates it.

Policy:

- **Retry** only failures that are safe by certainty: not delivered, or rejected pre-execution.
  Schedule with bounded backoff, or until `resetsAt` when known. A retry delay releases execution
  capacity.
- **Surface** quota exhaustion, auth, unknown outcomes, and exhausted recovery budgets as actions.
- **Recover** after confirmed worker or host loss by appending a linked recovery attempt to the same
  logical task, so anyone waiting on the task sees the eventual result, not the interruption. Drain
  available evidence, restore the session (`session/resume`, else `session/load`, else a transcript
  handoff), and show the last confirmed actions and what was in flight. Continue automatically only
  within the task's recovery policy. Repeating an ambiguous external effect requires reconciliation
  or approval.

**Admission.** Start with static limits: active attempts per **credential or quota group** (a group
can span models and hosts), and a separate limit on resident processes. Cooldowns from rate limits
apply to the group. A parent that waits on children **parks durably and releases its permit**,
otherwise a full pool of waiting parents deadlocks. Adaptive limits come later, once provider
feedback is measured.

**Checkpoints.** For managed worktrees, viz can record a baseline and result tree per attempt when
the checkout is quiescent, under an explicit file policy and retention. A checkpoint describes
captured repository content: it misses in-flight writes, external effects, and excluded files.
Restoring one is an explicit user operation.

## Durable dependencies and receipts

- **Dependencies, not shell waits.** A parent's wait is a persisted dependency on an exact child
  delivery and logical task. Recording the child's outcome and making a parked parent runnable happen
  in one transaction, once per dependency or joined batch. A live `viz agent wait` reconnects and
  reads the same result; a parked parent continues even after its shell or worker is gone.
- **Receipts.** Every mutating RPC (launch, send, answer, stop, delegate, cancel) carries a key bound
  to an authenticated stable environment and caller identity, the operation, and an input digest.
  Reusing a key with different input is rejected. Receipts replace the global `launch_requests`. The
  CLI takes `--request-id` and prints the key on uncertain outcomes; clients persist pending keys on
  the saved draft.
- **Peers.** Environments are identified by stable ids, not names. A peer deadline surfaces an
  **unknown remote outcome** and keeps reconciliation state; it never assumes remote work stopped.
  Late results and stops are fenced by delivery identity.
- **Clients** keep using retained journal cursors, and rebuild from an authoritative snapshot when the
  epoch changes (journal epochs change across server starts today).

## Durability levels

- **Daemon crash:** no loss. Workers and their spools are separate processes.
- **Power loss:** accepted intents and receipts are synced before they are acknowledged. The
  projection is synced before any spool segment it covers is deleted (WAL `synchronous=NORMAL` does
  not guarantee this by itself, so acknowledgment follows a checkpointed or `FULL` commit). Unsynced
  worker output may be lost; the worker is dead in that case too, and recovery applies.

## Beyond durability

Durability is the foundation for the experience that makes viz worth using with dozens of agents:

1. **One fleet inbox, ordered by what you can do.** Answer, review, authenticate, reconnect, and
   reconcile at the top. Each item shows the last confirmed progress, the current wait reason, the
   next retry, and the blocking dependency, with a direct action. You never open a transcript to find
   out why something stopped.
2. **Durable fan-out, join, and handoff.** A parent declares a batch with a budget and a cancellation
   scope, parks, and receives one structured bundle: results, diffs, checks, provenance. When an
   environment is lost, a portable handoff (original intent, base revision, captured changes,
   confirmed actions) lets another machine continue when it is safe.
3. **A reconciliation screen for ambiguous execution.** It shows what viz accepted, what the worker
   observed, what changed locally, and which external actions are uncertain, and lets you approve a
   specific continuation. Recovering without guessing whether the agent already ran the consequential
   step is what nobody else offers.

## Phases

| Phase | Delivers |
|---|---|
| P0 | Implicit idle eviction off by default (opt-in per harness, with vetoes). Explicit commit boundaries for answers (receipt + outbox) and stop (first commit wins). Submission receipts. Actionable setup failures; `queue_held` kept but visible with a release action. Retry only proven-safe pre-dispatch failures, using the structured error data adapters already send. |
| P1 | Linux daemon restart and upgrade continuity, end to end, for one harness session including a pending question and a host terminal: `viz worker`, generations, transient-unit placement, adoption, startup reconciliation, the event spool, atomic prefix intake, keyed outbound operations. |
| P2 | Attempts and logical tasks, failure reason and certainty, static admission by quota group with parked parents, durable dependencies replacing shell waits. |
| P3 | Recovery attempts after worker or host loss, the fleet inbox, the reconciliation screen, optional checkpoints. |
| P4 | Receipts on every mutation with stable environment ids, peer unknown-outcome handling, durable fan-out and join, adaptive admission, macOS supervision. |

## Verification

Extend the existing real-binary smoke suite (`crates/viz/tests/acp_smoke.rs`), which already runs
isolated daemons against a deterministic fixture with question, terminal, restart and lost-reply
coverage.

- **Fault injection at every boundary.** Fixture and failpoint barriers kill the daemon before and
  after: intent commit, pipe delivery, response append to the spool, projection commit, acknowledgment
  and compaction, and the replay-to-live handoff.
- **Assertions:** the same harness instance and a single `initialize`; prompt and terminal side-effect
  counts from the fixture; stable question identity; final history and outcome identical to an
  uninterrupted run; follow-up dispatch still works.
- **Cases:** a worker that exits during the outage with a response in its spool; partial frames and a
  torn spool tail; cancel/finish races; spool exhaustion; a second upgrade while the first old worker
  is still alive; idle eviction vetoed by a background child.
- **Power loss** is simulated separately from `SIGKILL` (drop unsynced spool and WAL state) and must
  land in the recovery path, never in a silently wrong history.
- **Provider failures:** fixture modes emit Claude- and Codex-shaped rate limits with `resetsAt`,
  quota exhaustion, overloads and auth errors; runs retry, wait, or surface as the policy says, and a
  quota group of 5 with 20 queued attempts never exceeds 5 active.

## Rejected alternatives

- **Byte-pump shim** and **per-environment supervisor**: see "Per-session workers".
- **External durable-execution engines (Temporal, Restate):** a server and programming model for a
  single-user, local-first tool. SQLite plus worker spools gives the guarantees here.
- **tmux or screen:** a live process without a protocol, events, or a control channel.
- **`KillMode=process` on the daemon unit:** leaves orphans in a stopped unit's cgroup without
  lifecycle or resource management.
- **Inferring non-execution from silence** to make automatic retries look safe: it repeats side
  effects.
- **Live migration of running agents between machines:** needs provider session state ACP does not
  expose. Portable handoffs and recovery deliver most of the value.

## Open questions

- Worker protocol shape: reuse viz's JSON-RPC framing on the control socket, or a smaller dedicated
  protocol.
- Spool budgets and retention defaults, and whether to keep the last turn's raw events for diagnosis.
- `systemd-run` subprocess versus a D-Bus client for transient units (start with the subprocess).
- Which harnesses can attest "safe to close", which would let eviction be on by default for them.
- How the fleet inbox and reconciliation screen fit the existing TUI and desktop layouts.
