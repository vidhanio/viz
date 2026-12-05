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
| Provider rate limit, overload, network failure | **Retried by the harness**, one request at a time inside the turn; viz admits sessions against shared quota and shows a harness that gave up as waiting, not failed. |
| Worker or harness death, OOM, user-manager stop | **Recovery with explicit uncertainty.** The logical task survives. A linked recovery attempt restores context and shows what was confirmed and what may or may not have happened. It continues automatically only where its recovery policy allows. |
| Machine reboot or power loss | **Automatic recovery at startup.** Accepted work, queued inputs, and delegation dependencies survive on persistent storage. When the daemon starts after boot, it reconciles each interrupted attempt and resumes eligible work without a client reconnect or a new prompt. Work with an ambiguous outcome surfaces the decision it needs. |
| Auth failure, exhausted quota, refused prompt, ambiguous outcome | **Surfaced as an action**, not buried as a failed run. |

Two rules underlie every row:

- **SQLite is the authority** for accepted work, decisions, and committed history. Everything else is
  a cache, a spool, or evidence.
- **Absence of evidence is not evidence of absence.** A prompt with no output may still have run a
  tool. viz never infers that something did not execute because nothing was observed.

## Who owns what

viz only takes on what nothing else can do. Each concern stays with the component that already owns
it:

| Concern | Owner | viz's part |
|---|---|---|
| Retrying a failed model request (rate limits, overload, network) | **The harness**, which can retry one request mid-turn and honor `retry-after` | Configure it (e.g. dsh's per-provider `retryPolicy`); record the reason when the harness gives up |
| Process supervision, readiness, liveness, memory limits, OOM | **systemd** (transient units, `Type=notify`, cgroups, `MemoryHigh`, systemd-oomd) | Start units, record generations |
| Durable, torn-write-safe local storage | **SQLite** | Use it, including for worker spools |
| Connections and typed requests | **`viz-rpc`** (`AGENTS.md`: the one implementation of connections) | The worker protocol is viz-rpc methods |
| Per-turn undo inside one harness | **The harness** where it exists (e.g. Claude Code checkpoints) | Cross-harness review artifacts only |
| Capacity across sessions sharing a quota, durable workspace state, receipts, recovery after harness death, honest status | **viz**: nothing else sees every session or owns the workspace | All of this document |

## Problems that motivated the design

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
   Harness retry policies are left at defaults too short for shared quotas: dsh gives up after about
   15 seconds of rate limiting, so a busy hour turns into failed runs.
7. **Waiting is a shell process.** A parent waiting on a child runs `viz agent wait` inside its turn
   (`crates/viz/src/cli.rs:562`). It dies with the parent's harness. Delegation settlement relists
   the parent without making it runnable in the same transaction (`workspace/delegations.rs:369`).
8. **Not every boundary is idempotent.** Answers and cancellations have no receipts,
   `launch_requests` is global, and several CLI paths mint a fresh key per invocation.

## Architecture

### Recovery on the existing daemon

The daemon's user service starts at boot with linger enabled by the host configuration. The
workspace database, referenced blobs, harness resume data, and managed checkouts live on persistent
storage. Startup settles interrupted attempts and reopens eligible queued work before any client
reconnects. The daemon uses the persisted dependency and its outcome to queue a continuation for a
parent whose waiting turn was interrupted. Recovery uses the original task identity and records what
is known about the previous attempt. When its effects are uncertain, the task needs reconciliation
before replay.

A reboot ends the daemon, harnesses, live terminals, and transient units. Automatic recovery ships
with the existing daemon. If the later continuity phase adds workers, startup also reconciles
their generations and ingests any committed spool evidence from the previous boot.

### Per-session workers own live execution

The continuity phase moves each live ACP session into its own **worker process** (`viz worker`, a
hidden subcommand).

- The worker reuses `viz-acp` unchanged in spirit. It owns the harness child (as its direct parent:
  `agy` exits when `getppid()` changes and every adapter exits on stdin EOF), the live ACP
  connection, negotiated capabilities, pending requests in both directions, the transcript fold,
  timers, and the terminal host.
- The daemon keeps scheduling, admission, authorization, SQLite, and canonical history.
- The worker exposes a versioned **semantic event stream** and **keyed commands** as `viz-rpc`
  methods and notifications over a private Unix socket, reusing viz's one transport rather than a new
  codec. Attach resumes the stream from a cursor; it never re-runs `initialize`, `session/load`, or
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

- The worker appends events to a **spool**: its own SQLite database (WAL), private permissions, one
  row per event, bounded per worker and per environment with space reserved for failure reporting.
  SQLite already provides torn-write safety, checksummed recovery and atomic appends; a hand-rolled
  framed log would re-implement them. A spool that fails integrity checks becomes a visible
  interruption.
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
  Spawning is idempotent by generation. The generations table is the only registry: unit and socket
  names derive from the generation, and systemd answers liveness. There are no metadata files to keep
  consistent.
- **Startup reconciliation** runs before any cleanup, worktree release, reconfiguration, or admission.
  Every recorded generation is classified as **live**, **starting**, **unreachable**,
  **incompatible**, or **confirmed dead**. Spools are drained first, so a worker that finished during
  the outage settles its run normally instead of being marked interrupted. Checkout occupancy and
  capacity reservations held by surviving workers are restored. An unresolved generation blocks any
  replacement until it is reconciled or deliberately fenced and stopped.
- **Linux placement.** Each worker is a sibling transient user service (`systemd-run --user`,
  `Type=notify`, `Restart=no`, unit-wide cleanup) that signals readiness with `sd_notify` once its
  socket is listening, as the daemon already does. Launch
  context and secrets go over the control channel, not the command line. A disposable test on this
  machine confirmed a sibling transient service survives the stop of the service that launched it.
  Workers use the same user manager as the daemon and keep their spools on persistent storage.
- **Upgrades.** SIGTERM means detach: the daemon exits and workers keep running. Stopping work is
  explicit (`viz server stop --drain | --kill`). New workers use the new executable (through the Nix
  wrapper, so `PATH` setup is kept). Old workers drain and exit. Their exact closure, including
  adapter files, is GC-rooted until they exit, including across a second consecutive upgrade. The
  daemon supports every still-live worker protocol version, or drains incompatible workers before
  upgrading.
- **macOS and unmanaged Linux** need a tested supervisor before they get the continuity contract.
  `setsid` alone gives no logout, cgroup, or orphan-cleanup guarantee. Until then they get the
  recovery contract.

### No idle eviction

viz stops closing idle harnesses. Harnesses do real work between turns (background shells and
monitors that later wake the harness), viz cannot observe that work, and guessing it from process
scans races fresh forks and misses descendants that call `setsid`. An idle harness costs memory, and
memory is the operating system's job: each worker unit gets `MemoryHigh`/`MemoryMax` and systemd-oomd
handles pressure. A harness that is killed that way takes the recovery path like any other worker
loss. Closing a session stays an explicit user action.

## Runs, attempts, and recovery

A **logical task** (the user's or parent's intent) has one or more **attempts**. Each attempt
records independently:

- **failure reason**: transient, rate-limited (with reset time), quota exhausted, auth/policy,
  context exhausted, refused, invalid, harness or worker lost;
- **execution certainty**: not delivered, delivered with no effect possible (adapter rejected it
  pre-execution), possibly executed, completed;
- **attempt count**.

The failure reason comes from what the harness reports when it gives up. It drives presentation and
admission, not retries.

Policy:

- **Model-request retries are the harness's job.** A harness can retry one failed request mid-turn,
  with the turn intact and `retry-after` honored; viz can only resend whole prompts, which is unsafe
  once anything ran. Harnesses are configured to retry patiently (dsh: a per-provider `retryPolicy`;
  Claude Code and Codex retry internally). viz never resends a prompt because of a provider error.
- **viz resends a prompt only when its own delivery failed**: the worker never accepted it or never
  wrote it to the harness. That is viz's failure, not the provider's, and it is certain.
- **Surface** rate limits the harness gave up on (with the reset time), quota exhaustion, auth, unknown
  outcomes, and exhausted recovery budgets as actions, shown as "waiting until …" or "needs you"
  rather than a generic failure.
- **Recover** after confirmed worker or host loss by appending a linked recovery attempt to the same
  logical task, so anyone waiting on the task sees the eventual result, not the interruption. Drain
  available evidence, restore the session (`session/resume`, else `session/load`, else a transcript
  handoff), and show the last confirmed actions and what was in flight. Continue automatically only
  within the task's recovery policy. Repeating an ambiguous external effect requires reconciliation
  or approval.

**Admission.** This is the one provider concern only viz can own: no single harness sees the other
sessions sharing its quota. Start with static limits on active attempts per **quota group** that
can span harnesses and models. Admit only workers ready to claim a run, so a checkout or setup
failure leaves the rest of its group runnable. Record a thread's wait reason when admission denies
its claim, publish it with the thread state, and wake the affected group when a slot opens. Later,
a harness that gives up on a rate limit starts a group cooldown until the reported reset. A parent
that waits on children **parks durably and releases its permit**, otherwise a full pool of waiting
parents deadlocks. There is no resident-process limit. Idle processes are a memory question for the
operating system (see "No idle eviction").

**Checkpoints.** Harnesses may checkpoint their own edits (Claude Code can rewind a session); those
stay the harness's. viz's checkpoints are cross-harness review artifacts: for managed worktrees, a
baseline and result tree per attempt when the checkout is quiescent, under an explicit file policy
and retention. A checkpoint misses in-flight writes, external effects, and excluded files. Restoring
one is an explicit user operation.

## Durable dependencies and receipts

- **Dependencies, not shell waits.** A parent's wait is a persisted dependency on an exact child
  delivery and logical task. Recording the child's outcome and making a parked parent runnable happen
  in one transaction, once per dependency or joined batch. A live `viz agent wait` reconnects and
  reads the same result; a parked parent continues even after its shell or worker is gone.
- **Receipts.** Launch, send, answer, and stop share one transactional receipt store. Bind a key to
  the authenticated caller, operation, and digest of the typed input. Reusing a key with different
  input is rejected. A receipt identifies the affected objects, so a replay reads their current
  state. An upgrade preserves accepted launch and send keys with their existing lookup scopes.
  Cancelling a delegated delivery can find the original launch or follow-up send. The CLI takes
  `--request-id` and prints the key on uncertain outcomes. Persisting the client's pending keys on
  a saved draft is a later recovery step.
- **Peers.** Environments are identified by stable ids, not names. A peer deadline surfaces an
  **unknown remote outcome** and keeps reconciliation state; it never assumes remote work stopped.
  Late results and stops are fenced by delivery identity.
- **Clients** keep using retained journal cursors, and rebuild from an authoritative snapshot when the
  epoch changes (journal epochs change across server starts today).

## Durability levels

- **Daemon crash:** no loss. Workers and their spools are separate processes.
- **Power loss:** accepted intents and receipts are synced before they are acknowledged. Sync blob
  contents and directory entries before committing references to them. The projection is synced
  before any spool segment it covers is deleted (WAL `synchronous=NORMAL` does
  not guarantee this by itself, so acknowledgment follows a checkpointed or `FULL` commit). Unsynced
  worker output may be lost; the worker is dead in that case too, and recovery applies.

## Beyond durability

Durability is the foundation for the experience that makes viz worth using with dozens of agents:

1. **One fleet inbox, ordered by what you can do.** Answer, review, authenticate, reconnect, and
   reconcile at the top. Each item shows the last confirmed progress, the current wait reason, the
   reset time it is waiting for, and the blocking dependency, with a direct action. You never open a transcript to find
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
| P0 | Idle eviction removed. Harness retry policies configured (dsh `retryPolicy`). Structured failure reasons from what harnesses report, shown as waiting/needs-you. Static admission by quota group. Synced workspace commits, answers committed before delivery, and durable stop intent checked in settlement. Submission receipts. Actionable setup failures and a visible release action for `queue_held`. |
| P1 | Single-daemon recovery after machine reboot or power loss. Boot activation, linked recovery attempts, eligible queued work resumed without a client, and durable dependencies for interrupted parents. |
| P2 | Linux daemon restart and upgrade continuity for a live harness session including a pending question and host terminal. Worker generations, transient-unit placement, adoption, event spooling, and keyed outbound operations with answer reconciliation. |
| P3 | Parked parents releasing admission, shared cooldowns, host-loss recovery where evidence is available, the fleet inbox, the reconciliation screen, optional checkpoints. |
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
  is still alive.
- **Power loss** is simulated separately from `SIGKILL` (drop unsynced spool and WAL state) and must
  land in the recovery path, never in a silently wrong history.
- **Machine reboot.** Reboot an isolated Linux VM with in-flight work and queued dependencies.
  Verify that the daemon starts before login, restores task identity and confirmed progress, resumes
  eligible work without a client, and asks for reconciliation instead of repeating an ambiguous
  external action. Verify that durably queued work and waiting parents reach their eventual result.
- **Provider failures:** fixture modes emit Claude- and Codex-shaped rate limits with `resetsAt`,
  quota exhaustion, overloads and auth errors after the harness has given up; viz never resends the
  prompt, shows the run as waiting or needing you with the right reason, and cools down the quota
  group. A quota group of 5 with 20 queued attempts never exceeds 5 active.

## Rejected alternatives

- **Byte-pump shim** and **per-environment supervisor**: see "Per-session workers".
- **External durable-execution engines (Temporal, Restate):** a server and programming model for a
  single-user, local-first tool. SQLite plus worker spools gives the guarantees here.
- **tmux or screen:** a live process without a protocol, events, or a control channel.
- **`KillMode=process` on the daemon unit:** leaves orphans in a stopped unit's cgroup without
  lifecycle or resource management.
- **Inferring non-execution from silence** to make automatic retries look safe: it repeats side
  effects.
- **Retrying provider errors in viz:** viz can only resend whole prompts; the harness retries the one
  failed request with the turn intact.
- **Idle eviction with process scans:** guesses at harness-internal work; memory limits and
  systemd-oomd own memory pressure.
- **A custom spool file format or worker codec:** SQLite and `viz-rpc` already solve torn writes,
  framing and typed requests.
- **Worker metadata files for discovery:** a second registry next to the generations table and
  systemd.
- **Live migration of running agents between machines:** needs provider session state ACP does not
  expose. Portable handoffs and recovery deliver most of the value.

## Open questions

- Spool budgets and retention defaults, and whether to keep the last turn's raw events for diagnosis.
- `systemd-run` subprocess versus a D-Bus client for transient units (start with the subprocess).
- How the fleet inbox and reconciliation screen fit the existing TUI and desktop layouts.
