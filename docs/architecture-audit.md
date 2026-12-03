# viz architecture audit — consolidated findings

Consolidated from 13 read-only auditor reports in the architecture-audit thread. This document records findings, evidence, proposed invariants, deletion candidates, and unresolved disagreements. **It makes no decisions.** Where auditors proposed different cuts or sequencing, both positions are preserved.

**Baseline:** `952671e` (`revert: pin workspace readers to the startup database`), working tree clean. Other commits referenced by the reports include `67bc80a` (reader pinning, reverted), `4b83518` (handshake/desktop-state refactor), `5fb6be3` (one WebSocket), `15f09e9` (shared draft writes), `cc2a380` (whole-document TUI diff), and `5411967` (structured Git diffs). Rune pin: `8a40d59`; `opencode-rune` `dev` at the time pointed at Rune `6f0df42`.

**Method:** all 13 reports were source-traced and read-only. No source was edited. No builds, tests, timed compiles, process tests, or harness probes were run. Build-time effects below are predictions and size proxies, not measurements. File:line references are as reported at the baseline and may drift.

One auditor could not enter the dev shell because `/tmp` was a full 8 GiB tmpfs. That is an environment constraint, not a repo constraint; its timing method calls for a disk-backed `TMPDIR`/`CARGO_TARGET_DIR`.

**Inputs used by the auditors:** the `rust-best-practices` skill; root, server, and desktop `AGENTS.md`; all `crates/*/Cargo.toml`; `Cargo.lock`; `flake.nix`; Cargo metadata; the ACP v1 schema (`agent-client-protocol-schema 1.21.2`); Rune at the pin; and `opencode-rune` `dev` (`ARCHITECTURE.md`, `session-view`, `code-view`, switcher/command/composer patterns).

The audit was driven by three user asks: find large-scale simplification and deletion opportunities across desktop, TUI, and server; split into many small crates for compile time and enforced boundaries; and evaluate ACP, Rune, and `opencode-rune` primitives that could replace hand-rolled viz logic.

---

## 1. How to read the findings

- **Proven** means traced from code, contracts, or commit history.
- **Bet** means inferred product intent. Each bet names a falsifier: evidence that would make the opposite behavior correct.
- **Proposed invariant / shape** is the reporting auditor's recommendation, not a decision in this document.
- **Deletes** lists code the auditor believes could disappear if the invariant holds. Rough line counts are source-line ranges, not guaranteed savings, and items overlap across findings.
- **Smallest cut / test** is the auditor's suggested independently testable slice, kept for the agent who eventually decides.
- **Impact** labels are descriptive: data loss, wrong result, stale UI, state ownership, compile/packaging, maintainability.

No implementation order is implied by the section order.

---

## 2. Cross-cutting diagnosis

Most findings reduce to one structural pattern: **a concept has two owners, and the second owner drifts.**

### 2.1 Ownership map

- **Server durable state.** State directory: `Workspace`/`Database`/readers/reconciler/second process (**SRV-1**). Transcript order: pre-minted entry ids vs serialized commit order (**SRV-2**). Publication: caller vs `Tx::after` (**SRV-3**). Harness process: worker vs disposable housekeeping (**RUN-1**). Turn execution: prompt driver vs continuation runtime (**RUN-2**). Terminal run writing: `settle` vs import's direct `INSERT` (**RUN-3**). Busy predicate: shelf vs triage (**RUN-4**).
- **Delegation.** Child question: run state vs wait outcome (**DEL-1**). Task status: durable row vs cached reachability bit (**DEL-2**). Cancellation: durable `stop` intent vs in-memory `stopped` set (**DEL-3**). Native subagent identity: ACP session vs viz thread/run token (**DEL-4**).
- **Protocol and transport.** Connection authority: `ctx.scope` vs `Principal::Peer` (**NET-1**). Session negotiation: upgrade headers vs pre-session `hello` (**NET-2**). Thread metadata: `ThreadSummary` vs `ThreadState` (**NET-3**).
- **Composer and client policy.** Draft state: server `Prompt` vs TUI display string vs desktop `DraftData` (**CMP-2**). Draft sync: TUI machine vs desktop machine (**CMP-2**). Submission identity: desktop keys vs TUI none (**CMP-1**). Harness catalog: persisted server profile vs client retention (**HAR-1**). Harness choice: server vs desktop vs TUI resolvers (**HAR-2**). Checkout intent: client `None` vs server inheritance vs explicit Local (**CHK-1**). Git capability: filed project vs actual checkout (**CHK-2**).
- **Client navigation and commands.** Thread visibility: sidebar vs palette vs TUI resume (**UI-1**). Command metadata: desktop palette vs TUI builtins vs footer/README (**UI-2**). Overlay precedence: ad hoc surface lists vs actual open surfaces (**UI-3**).
- **Transcript and rendering.** Folded history: live structures vs committed structures (**TR-1**). Diffs: server stats vs desktop cache vs TUI recompute (**TR-2**). Virtual-row identity: content revision vs key sequence (**TR-3**). Live tail: `State` vs `Live` delta (**TR-4**). ACP message identity: `message_id` vs kind-based coalescing (**TR-5**). Scrollback: terminal vs app-owned document (**TERM-1**).
- **Desktop shell.** Pane geometry: `Model.panels` vs Rune `PaneState` (**DESK-1**). Keybindings: label table vs manual matching (**DESK-2**). Sidebar outline: rendered cache vs fresh re-derivation (**DESK-3**). Preview state: production state vs scene-only state (**DESK-4**).
- **Build.** Transport/presentation: `viz-client` serves both the server (peer transport) and the frontends (view state) (**BLD-2**, **BLD-3**).

### 2.2 Recurring deletion classes

- **Second state machines:** TUI/desktop draft synchronization, thread visibility, command metadata, overlay precedence, live/committed transcript folding, diff caching, pane geometry, harness resolution.
- **Second writers or executors:** import bypassing `settle`, autonomous continuations bypassing the prompt turn driver, archive using disposable housekeeping while the worker holds the session, callers publishing after a committed transaction.
- **Mirrored caches:** `tool_diffs` keyed by size, `render_version` hashing content and clock, `SidebarOutline::derive` during navigation, `sync_widgets_from_model` for scenes, bidirectional `PanelsState`/`PaneState`, `Task.reachable`.
- **Dead or duplicated fields:** `Prefs.window`, `draft_focused`, `ToolCall.parent`, `ToolContent::Session`, `ImportedTurn.answer`, `ThreadState` metadata, `SavedSession` observed-option write.
- **Redundant protocol lanes:** the pre-session `hello` after an authenticated upgrade, `StopThread { run: None }` as implicit stop-all, `State` plus `Live` as separate non-atomic updates.
- **Client-side policy that belongs to the server:** harness retention and first-configured fallback, child visibility predicates, command availability, checkout base resolution, Git capability gating.
- **Upstream/vendor candidates:** `rune-kit::diff::FileDiff`, Rune `PaneState`, Chord `matches_tx`, ACP `ContentChunk.message_id` and `PlanRemoved`, `opencode-rune` command registry/switcher/diff-state shapes.
- **Crate cuts that do not isolate a consumer:** `viz-store`, `viz-protocol`, `viz-git`, `viz-completion` without a replica split, `viz-desktop-ui` without a second Rune consumer, `viz-tui-view` without a host trait.

### 2.3 Recurring invariants

- One durable owner and one writer per durable fact.
- Allocate identity before side effects; make retries idempotent with that identity.
- Assign transcript order at commit; publish exactly once from the committing transaction.
- The server is authoritative for lifecycle, catalog, launch defaults, and reachability; clients send explicit intent and display server-resolved state.
- Invalidate render state by structural identity, not by content churn.
- Stop, archive, and delete actions need an explicit scope; `None` must not silently mean “everything.”
- A crate split is justified by a consumer/dependency cut or an enforced boundary, not by file count; measure before adding units.

---

## 3. Findings

### 3.1 Server durability and startup

#### SRV-1. A missing database can authorize deletion of live workspace data

**Impact:** data loss, highest severity. **Confidence:** proven from code plus the reverted commit pair.

`Database::open` unconditionally creates and migrates, while readers are lazily opened with `SQLITE_OPEN_CREATE`; `query_only` does not prevent creating an empty file (`workspace/db.rs`). `Workspace::open` creates/canonicalizes the directory, creates `blobs/`, opens the DB, then runs `reconcile_startup` unconditionally (`workspace.rs`). Startup reconciliation deletes every blob with no row, every attachment directory whose thread is absent, and every scratch directory not referenced by a thread/project; periodic reconciliation repeats it every minute (`workspace/reconcile.rs`).

The reverted pair is decisive: `67bc80a` eagerly pinned the read pool after migration; `952671e` reverted it 48 seconds later because a missing mount still creates an empty DB. Pinning readers closes the lazy-reader path-following window, but it does not stop the writer from creating an empty DB at the missing path, and it does not stop the periodic GC from resolving the mounted real blobs against the empty DB.

Failure modes:

1. Normal restart with an existing DB is safe.
2. A state dir with a missing `workspace.sqlite3` but populated `blobs/`, `attachments/`, or `scratch/` (single-file restore, wrong path, interrupted move) creates an empty DB, then deletes real files before any client connects.
3. A late mount: startup creates an empty DB on the lower filesystem; when the mount appears, the writer holds the hidden inode, lazy readers can create a second empty DB at the mount, and the periodic GC deletes the mount's real files.
4. A second server on the same state dir shares SQLite but has its own leases/revision; its GC cannot see the first process's staged blobs and can delete them.

**Proposed shape.** Initialize a state directory exactly once, by the process that exclusively owns it, and run destructive reconciliation only after the DB is open against the directory it was created in. Acquire a non-blocking exclusive `flock` on `$STATE/<env>/.lock`; fail clearly if held. Classify the directory before opening: existing DB, empty first run, or no DB plus non-empty managed dirs (must fail, never create). Record `dev`/`ino` after migration and verify it before destructive sweeps; a mismatch fails closed. Remove `SQLITE_OPEN_CREATE` from readers and open them eagerly after migration. Gate destructive startup work on the identity check and skip it for a DB created in this process. Add `RequiresMountsFor` to the systemd unit as defense, not as the fix.

**Deletes/risk.** Roughly 30–50 lines plus a lock/guard: lazy reader connect, reader `SQLITE_OPEN_CREATE`, unconditional sweeps. A legitimate state-dir move then needs an explicit override; `flock` has NFS caveats; a bind-mount change may false-fail in the safe direction. Verify against a copy of real state: first-run empty dir, populated dir without DB, renamed/replaced dir, second process, then `acp_smoke` and `nix build .#viz`. Removing reader creation alone is **not** the smallest complete safe cut; the creation guard plus sweep gating is, and the reverted pinning fix must not be re-landed alone.

#### SRV-2. A concurrent append can hide a committed transcript entry

**Impact:** silent transcript hole. **Confidence:** proven from code paths.

`Publisher::prepare` mints `EntryId::new()` before any transaction (`store/transcript.rs`), called from `runtime.publish` before the write (`workspace/runtime.rs`). Every other append mints inside the write, and those commits are serialized by the writer, so their ids follow commit order. A pre-minted publication does not. `EntryId::new` is strictly increasing per process, but `deliver_task` can mint and commit B after A was prepared and before A commits; B > A. `refresh_watch` advances `watch.last` to the last fetched id and queries `WHERE id > ?` ordered by id. A watcher that sees B and advances will never fetch A. A page reload that would show A is absent; the live transcript has a silent hole.

This happens when a delegated task settles while the parent thread's worker is publishing a batch, especially with media/blob staging. Task supervision is independent of the parent (`tasks.rs`), and `deliver_task` is the external appender (`workspace/tasks.rs`). A tool-update publication has the same hazard for the target entry's live payload.

**Proposed shape.** Transcript order is commit order. Either assign the id at commit, or allow only one appender per thread and advance the cursor only over a contiguous commit prefix. Fix options:

- **Smallest behavior-preserving:** a per-thread publication gate. Acquire it in `runtime.publish` after media extraction and before `Publisher::prepare`, hold through `db.write`; acquire the same gate in `deliver_task` before staging, hold through its write. Clone the per-thread `Arc<tokio::sync::Mutex<()>>` before awaiting; the writer never takes it, so there is no lock-ordering issue. Every future external appender must take it.
- **Single-appender alternative:** route `deliver_task`'s `TaskResult` through the parent worker/wake run. Cleaner ownership, but changes when a task result becomes visible (currently at delivery, before the wake run starts).
- **Commit sequence:** add per-thread `entries.seq`, use it for the watch cursor, order clients by it. Most durable; requires migration, protocol, cursor, and client ordering changes.

**Deletes/risk.** Delete the assumption that mint order is delivery order and the manual cursor advance without a gap check. The gate is ~20 lines plus a map; a gate held across blob staging delays wake runs; document that every external append path must take it. Test with a test-only barrier after `Publisher::prepare` (no sleeps): prepare A, commit B, release A, assert a watcher at B still receives A and ids are in commit order. A store-level test can pin today's bug (`entries_after(B)` misses A) first.

#### SRV-3. Committed mutations can publish outside their transaction

**Impact:** durable state changes without a published update. **Confidence:** proven from code.

`Tx::after` hooks run on the writer after commit, but call sites still publish after the write. `open_watch` commits `mark_read`, then calls `ws.relist(thread)` outside the write (`notifications.rs`); if the watch request is cancelled after commit, the unread clear is durable but no `Thread(relist)`/`ThreadUpsert` reaches other clients. `Runtime::abandon` settles the run in one write and calls `self.settled(thread)` after it (`runtime.rs`); a cancelled runtime leaves the settlement in SQLite but unpublished. The in-memory `revision` advances only on those calls, so it does not cover the committed write.

`snapshot` reads `revision` before its rows, which is safe only because a stale rev over-invalidates. The writer's after hooks run inside `catch_unwind`; a hook panic does not kill the writer, but it panics the caller and skips the remaining hooks.

**Proposed shape.** Every committed mutation registers its publication (entity change, revision bump, relist/settled notification) on its own transaction; publication runs exactly once after commit from the writer; callers cannot emit outside `Tx::after`. Add a typed `Tx::publish`/`Tx::notify` list, run each hook in isolation after commit, and make `emit_entity`/`relist`/`settled` private to the writer path. Move `open_watch`'s relist inside the `mark_read` write's after hook; move `abandon`'s settled into each write's hook or register it before post-commit work. Keep non-DB post-commit work (worktree/dir removal) outside, but register its notification before the await.

**Deletes/risk.** Delete the manual relist and manual settled calls, and any other `db.write` followed by `emit_*`/`relist`/`settled`. Events and revision are preserved; a mutation publishes even if its caller disconnects; a request cannot return before its publication hook. Hooks capture `Arc<Workspace>` and run synchronously; keep the in-memory revision (moving it into SQLite adds a write per transaction and does not fix SRV-2). Test that `mark_read` on an unread thread emits exactly one `ThreadUpsert` after commit and none if no rows matched, and that dropping the caller after the write does not lose the event.

### 3.2 Runs, settlement, and input

#### RUN-1. Archive/unarchive can start a second harness process against a live session

**Impact:** two processes on one saved session; wrong harness-side archive/unarchive. **Confidence:** proven from code, subject to the “archive is hide-only” bet.

`housekeeping.rs` states the disposable path is for “sessions no process has open.” Delete enforces that by removing and closing the worker before `housekeep` (`thread.rs`). Archive does not: `triage.rs` commits `archived` and calls `housekeep` directly, while `Archive`/`Unarchive` have no busy check (`lifecycle.rs`). The worker keeps an idle session for ten minutes (`worker.rs`), so archiving a working or warm thread starts a second process with the same saved session ID and issues `session/archive` or `session/unarchive` (`housekeeping.rs`). On failure the server only logs and keeps local `archived` set (`sessions.rs`).

**Proposed shape.** A saved session ID has one live process. Housekeeping is only for a session the worker has released, or is routed through the worker that owns it. Delete the direct `self.housekeep` in `triage.rs`. Either reject `Archive`/`Unarchive` while `working` and factor the worker close from `thread.rs` into a shared release step before `housekeep`, or add a worker request that runs the archive command on the live session when idle. Keep `housekeep` for sessions with no worker.

**Behavior/risk.** Idle archive still hides immediately; archive of a busy thread is rejected or deferred. The bet is that archive is hide-only; if ACP archive is documented process-independent and writes no session state, then only serialization is needed. Harness archive capability may be absent; `housekeep` already no-ops. Test with a fixture that logs process start/archive markers; hold a turn, archive, release, assert one process and command ordering. Smallest cut: route through the worker only when `workers.get(thread)` exists; otherwise use the disposable path.

#### RUN-2. Autonomous continuation is a second turn executor

**Impact:** continuations can admit permission requests but cannot use MCP tools; terminal output is not enriched. **Confidence:** proven; product intent is a bet.

`runtime.rs` builds a continuation `Transcript` with `Arc::default()` receipts and never calls the MCP activation used by prompt turns (`drive.rs`). It claims a run via `driver.begin` and is therefore visible to `admit` and `stop`, but an MCP tool call during it gets “No active ACP turn” (`mcp.rs`). Its publish path also skips `fill_terminals`/`fill_live_terminals`, which every prompt publish uses (`drive.rs`). It carries its own `ContinuationEnd`, `CONTINUATION_*` deadlines, duplicate `update_open_patches` tool tracking, and a second `TurnEnd` construction.

**Proposed shape.** One turn executor and one publish path. A continuation is a turn with no prompt and an idle-termination policy, not a separate protocol implementation. Delete `ContinuationEnd`, `CONTINUATION_QUIET/TOOLS`, `update_open_patches`, and the duplicated transcript/loop. Extract `Session::begin_turn` (receipts + MCP activation) and `Session::publish` (terminal fill + live fill), use both from prompt and continuation paths. If autonomous turns are intentionally tool-less, instead delete the open-tool tracking, the 120s tool deadline, and the ability to admit requests during a continuation; do not leave a run that can ask for permissions but cannot use tools.

**Behavior/risk.** Continuations gain MCP tools and terminal output, with tool side-effect risk. Test an idle fixture that emits a tool call with a terminal reference and an MCP call; assert output is filled and the MCP result succeeds. Smallest cut: share only the terminal-fill function first; it is independently testable without changing tool policy.

#### RUN-3. Import writes terminal runs directly, bypassing settlement

**Impact:** imported runs miss shared lifecycle/setup invariants; two terminal-run writers. **Confidence:** proven.

`import.rs` inserts completed runs with `INSERT INTO runs` and manually supplies `answer`, `prompt_entry`, and `end_entry`. It skips `runs::settle`, the only live writer that withdraws pending requests, applies `lifecycle::on_run_end`, clears `setup_failed`, and links the end entry. Recovery already synthesizes end entries through `settle`, so import is inconsistent with the server's own synthetic-history path. `ImportedTurn.answer` duplicates `RunEnd.answer`.

**Proposed shape.** Every terminal run row is produced by one run writer, including imported history. Delete the direct `INSERT` and the duplicate `answer`; add `runs::record_completed` (or `settle_new`) that inserts the queued/run row and calls `settle` with `EndStatus::Completed`; call it from `persist_turns`. Preserve exact prompt/end entries and historical read status (`watched = true`). No schema change.

**Behavior/risk.** Same entries and status; import gains lifecycle/setup invariants. `settle` touches `updated_at` and lifecycle; pass watched to avoid unread, and keep import's title/last-input policy. Test two imported turns: one completed run per turn, end-entry parity, next prompt resumes the imported session. Smallest cut: replace only the terminal `INSERT` with `settle` after inserting the run row through a shared helper.

#### RUN-4. Triage's busy check ignores owed delegated tasks

**Impact:** Settle can succeed while a child result is still owed; the result reopens the thread. **Confidence:** proven, conditioned on “Settle is final.”

`store/lifecycle.rs` defines `waiting_on` as tasks under the parent with `delivered = 0`; `shelf` treats that as Working, and `WaitThread` waits on it. But `triage` receives only `activity.working`, and only Settle checks it. A parent with no local run but a pending/running child task therefore passes Settle. When the result arrives, `tasks.rs` appends the result and enqueues a run via `runs::enqueue`, whose `on_agent_activity` path reopens the settled thread. The settle was not final.

**Proposed shape.** One busy predicate for shelf and triage: `working || waiting_on > 0`. Settle requires no local run and no undelivered task result. Change `lifecycle::triage` to take `&Activity` instead of `working: bool` and remove the bool plumbing at `triage.rs`. Keep Archive as a separate policy decision if hiding a waiting thread is intentional.

**Behavior/risk.** Settle while delegation is outstanding is rejected; the user must wait, stop, or let the result arrive. This is only correct if Settle means “all work is done, including owed child results.” If Settle is only a visual shelf and task results are expected to reopen it, the current behavior is intentional. Test `Activity { working: false, waiting_on: 1 }` expecting `Rejection::Working`, plus a delegated-task integration test for the wake path. Smallest cut: the pure decision test plus the signature change.

#### RUN-5. Esc and `/stop` cancel the steering queue, not just the running turn

**Impact:** queued prompts and delegated work are discarded/wrongly stopped. **Confidence:** proven from client calls and server cancel semantics; product intent is a bet.

Clients send `StopThread { run: None }` on Esc/abort (TUI `lib.rs`, `app/mod.rs`; desktop `composer/ops.rs`). The server's `cancel` treats `None` as “everything”: it cancels every queued run and also stops subagent tasks (`workspace/runs.rs`, `workspace/decisions/runs.rs`, `workspace/thread.rs`). UI copy says “Interrupt the running turn,” `/queue` says queued messages wait for the turn to stop and can be edited, and README says sending while working steers by stopping the current turn.

**Proposed shape.** Interrupt targets the active run only. Queued user inputs remain queued and become the next run; subagent tasks remain unless the user invokes an explicit stop-all (`/delete`, archive, or a distinct command). Expose the active `RunId` in `ThreadState` (or add a `StopScope`) so clients can target it; use `run: None` only for explicit stop-all callers. Remove implicit stop-all from the interrupt path. Split `StopThread` semantics into active-turn vs stop-all, or add `active_run` to `ThreadState` and pass it. Move `tasks::stop_tasks_of` behind the explicit all-scope.

**Behavior/risk.** Interrupt leaves queued prompts to run next. Existing callers relying on `None` as stop-all must migrate; this is internal protocol, so no shim is needed. The scheduler may start the next queued turn immediately; that is intended steering, but tests should assert ordering and task preservation. There is no active-run field today, so this needs a wire addition rather than a client guess. Test with two queued prompts: stop the active run by id, assert both queued runs remain, then assert the next starts.

### 3.3 Delegation and peers

#### DEL-1. A delegated child's question is treated as a timeout, not an outcome

**Impact:** remote child blocks indefinitely; parent cannot discover the question from its task list; README promise is unmet. **Confidence:** proven for local/remote paths; parent wake is new behavior.

`wait_run` declares done only when `!runs::is_working(...) && !tasks::owes(...)`. A pending harness question is a `RunRequest` in `ThreadState.requests`; the child's run remains `running`, so `is_working` is true and the wait times out. `Tasks::step` maps `waited.timed_out` to `{}` and retries. `deliver_task` refuses anything not settled. The parent is never given input, the task stays Running, and the child waits indefinitely unless a human finds that exact child thread and answers.

Local UI can infer a question from the child `ThreadSummary.attention`, which `AgentStanding::for_task` does. That path does not cover remote tasks: `Task` has no attention field, `TaskStatus` has no blocked state, and the TUI only passes a child summary when `local && reachable`. README claims answers to a child's questions can be given from the parent; remote parent UI cannot even discover the request. The parent agent could call `thread_state` and `thread_answer`, but nothing tells it to.

**Proposed shape.** A pending child request is a first-class wait outcome, not a timeout. `WaitResult` should carry the child's pending requests (or `wait_run` should return a `WaitOutcome` enum). The task supervisor records a blocked/attention state, keeps the task active, and — full fix — delivers one deduplicated parent input naming the child thread and request so the parent agent or user can answer via the existing `thread_answer` path. Do not mark the task settled or delivered.

**Changes.** Extend `WaitResult` with pending `RunRequest`s; query pending requests in the same read in `wait_run` and return early. In `tasks.rs`, distinguish `Blocked` from `TimedOut`; set task attention instead of looping. Add `TaskStatus::Blocked` or, better, `Task.attention`/request id; update `workspace/tasks.rs` encode/decode and `tools/views.rs`. Add a parent delivery path with a persisted asked-request id to avoid redelivery after restart. Update `AgentStanding::for_task` to read task attention, not only a local child summary; delete the local-only conditional in `app/agents.rs`.

**Behavior/risk.** Completed/failed/cancelled delivery remains exactly once. Waiting now returns on a question; tasks remain active; remote parent UI can show a question; parent agent wake is new. Persisting attention/asked-request requires a migration; using only `TaskStatus::Blocked` needs careful exclusion from `TaskOutcome` and `is_settled`. Test with a fixture harness that asks a question: delegate, assert wait returns the request, task is not settled, parent can answer, child completes, and reconnect does not redeliver. Smallest cut: wait returns the pending request while the child is still running; task supervisor sets a non-final blocked state; task list exposes it. Add parent wake later.

#### DEL-2. Durable task outcomes are overwritten by sampled peer reachability

**Impact:** completed remote work renders Unreachable offline; running remote work loses its cancel affordance; removed-environment tasks retry forever. **Confidence:** proven from source; product intent is a bet.

A task's `reachable` bit is computed from the live peer link when the task is wired (`tasks.rs`, `workspace/tasks.rs`) and cached by the client (`connections.rs`). Task upserts are the only thing that refreshes it; there is no environment-change event, and the environment list is loaded once then stored without deltas. `AgentStanding::for_task` returns `Unreachable` before it looks at the task status, and `active` excludes it. Therefore:

- A completed remote task after a resync while its peer is down renders “Unreachable” instead of its durable Completed/Failed outcome. The historical `TaskOutcome` path deliberately omits reachability (`history.rs`); only the live path conflates them.
- A running remote task whose link drops renders Unreachable, is not `active`, and loses its cancel affordance (desktop `cancel_task` is `active.then(...)`; TUI `open_cancel` filters `standing.active()`). The `task_cancel` MCP tool still works, so agents retain a control the human loses.
- Open-link actions are gated stale: an offline task keeps `reachable = true` until a resync, so its “open thread” clicks a dead link.
- A task whose environment was removed or renamed is permanently stuck. `Peers::require` returns `Unavailable`, `step` retries every non-rejected error forever, and `cancel` only sets `stop`. No path settles a Pending/Running task whose environment is no longer configured; the UI hides its cancel because it is Unreachable. The error text “its child thread is gone” is misleading here.

**Proposed shape.** Task status is a durable row. Environment reachability is a live, separate axis. Reads of the ledger never depend on the link; actions gate on the live axis. Every client has a current environment view; the server publishes link transitions. A task whose environment no longer exists becomes a terminal durable failure/cancellation, not an unbounded retry.

**Changes.** Smallest status fix: move the status match in `AgentStanding::for_task` ahead of the `!reachable` return; `Unreachable` is no longer returned for tasks. Add a `present` unit test and a TUI `open_cancel` test with an unreachable Running task. Full authority: delete `Task.reachable`, its server write, its snapshot use, and `AgentStanding::Unreachable`/labels; replace link gates with a live `is_reachable(environment)` helper over the client's environment map. Keep a fresh `unreachable` in the MCP `TaskLine` by computing it in the adapter from `Peers` at call time. Add `WorkspaceChange::Environments`/`EnvironmentUpsert` (following the `Harnesses` pattern), publish on `PeerLink` transitions, update client/TUI maps. Add an absent-environment check in `step`: if `!local && peers.get(env).is_none()`, settle Failed with a clear message, or Cancelled when `task.stop`.

**Behavior/risk.** Completed remote work shows its true outcome offline; running remote work shows Running and is cancellable; open-link actions are live-gated; removed-environment tasks terminate. `Task` is wire-only and `TaskOutcome` is unchanged, so no DB migration; regenerate the protocol schema. The environment event is the main risk: without it, link gating merely moves from a stale task bit to a stale environment map. The existing `acp_smoke` covers only a live peer; a link-flap test needs a two-server peer harness the repo currently lacks.

#### DEL-3. Cancellation is a one-shot side effect, and a deadline can close the whole peer link

**Impact:** a “successful” cancel can leave the remote child running indefinitely; a timeout aborts unrelated peer RPCs. **Confidence:** proven from source.

`Tasks::stop_child` records the task id in a permanent `stopped` set and spawns one attempt (`tasks.rs`). A failure only logs; `supervise` calls it every 30s but the set suppresses retries; `step` never re-issues a stop while waiting. A process restart grants exactly one more attempt. For a peer that is down at cancellation time, the attempt hits the 8s `RPC_TIMEOUT`, logs, and the task remains Running indefinitely; the user's cancel and the MCP `task_cancel` have both returned success. `stop_child` passes `Duration::ZERO` as the extra wait, while `Thread::stop` itself waits up to 120s for the ACP turn to end; even a reachable stop can exceed the client deadline. The timeout path closes the shared peer client (`environments.rs`), aborting unrelated in-flight RPCs — including a `LaunchThread` whose failure settles a different task as Failed. `Thread::stop`'s 120s wait is redundant for every caller that already has a `wait`/watch.

**Proposed shape.** `tasks.stop` is the durable command; in-memory state is an in-flight guard, not a record of a completed attempt. Every supervisor claim re-asserts the stop while the child is not observed stopped. The RPC deadline is compatible with the server's stop semantics, and a per-call timeout never closes the shared transport.

**Changes.** Replace `stopped` with `stopping`: the loop retries with `RETRY_MIN..RETRY_MAX` while the task exists, is undelivered, and `stop` is set; exits on success, on a `rejected()` error (child/thread gone), or when the task settles. Remove the guard on exit; on restart the set is empty and `supervise` re-claims. Alternatively fold stop into the task driver's `step`/`wait` loop. Make `Thread::stop` commit and return without the 120s wait; callers that need the end use `WaitThread`/the thread watch. Remove `client.close()` from the per-call timeout; drop the pending call and ignore a late response. Keep closing on transport/protocol failure or explicit shutdown. Apply DEL-2's absent-environment settlement so stop retries cannot spin on a removed peer.

**Behavior/risk.** A stop returns after committing the cancellation; the child may still be finishing. Cancellation survives a partition and reaches the child when the link returns. A timeout no longer tears down unrelated RPCs. This deliberately changes the `StopThread` blocking contract. The echo fixture needs a long-running prompt (a `hold` prompt) so cancel can be exercised before completion; the current `delegate` prompt completes too fast. The smallest real test is a task cancelled while its peer is down, then the peer restored: assert the child is immediately cancelled and exactly one TaskResult is delivered. A unit test can assert the retry loop until a mocked `stop` succeeds; the current `stop_child` calls real `Workspace`/`Peers`, so the two-server harness is the honest cut.

#### DEL-4. Harness-native subagents have no identity

**Impact:** capability advertised nowhere, parent hints dead, and a native child's viz tool calls are attributed to the parent. **Confidence:** proven; product value is a bet requiring a harness probe.

ACP v1 supports `SubagentUpdate`, `SessionMessage`, and `SessionMessageChunk`, gated by the client's `subagents` capability. `viz-acp` builds `ClientCapabilities::new()` without it (`interaction.rs`), so conforming harnesses must not send those updates; even if they do, `Transcript::fold` drops them at the catch-all. The only parent signals ingested are the vendor `claudeCode.parentToolUseId`, stored in `ToolCall.parent`, and `ToolCallContent::Session`, filtered before storage. No consumer reads either: desktop `subagent_entries` infers subagents from tool names, the TUI agent view lists tasks/children, and there is no native child-session model.

Worse, the MCP identity is per thread/run, not per ACP session: `Grant { thread, active }`, `ToolScope { thread, run }`, and the token is minted per thread. A harness-internal subagent sharing the parent's token acts as the parent; `delegate_task` sets the task's parent from `scope.thread`, and `Task.parent` is a `ThreadId`. If a native subagent calls `delegate_task`, the work is silently flattened into the parent's task list, and the vendor `parentToolUseId` cannot repair the ledger's parent or the tool call's authorization.

**Options.** **Adopt:** advertise `.subagents(...)`; handle `SubagentUpdate`/`SessionMessage`/`SessionMessageChunk` in `transcript.rs`; add a durable child-session representation in `viz-acp`/`viz-protocol`/client, rendered in the parent transcript; keep native children out of `Task`/thread rows. Make the MCP grant/request session-scoped (or reject viz tools from child sessions) and pass the verified session id into `delegate_task`. **Retire:** delete `ToolCall.parent` and its parser; old entries tolerate the unknown field, and `meta`/`raw_input` retain the vendor hint. Delete the `Session` content producer; keep `ToolContent::Session` only if a harness can send it and the parser must accept it, otherwise remove it and migrate stored entries. Leave the capability off and document the `_ => {}` arm as the unsupported-update policy.

**Behavior/risk.** Option A is a wire/schema/stored-payload and control-plane change. Option B is behavior-preserving, but the `Session` variant may be required to parse harness input. The dangerous middle is the current state: capability off, dead parent hint, thread-scoped token that attributes child actions to the parent. Option B is testable now: deserialize an old entry with `parent`/`session`, assert it loads and renders. Option A's independently testable piece is a synthetic `SubagentUpdate` fold test; the real cut is a harness probe. MCP attribution requires a real harness that lets a child call viz tools; the echo fixture's MCP bridge runs in the parent process and cannot prove it.

### 3.4 Transport, handshake, and thread representation

#### NET-1. A proxied user is authorized as a peer in `thread.launch` and `thread.answer`

**Impact:** a remote user cannot answer permission requests and launches children under the wrong environment. **Confidence:** proven from code; the migration's inference is a risk.

The proxy dials the peer with `delegation: false` (`server/socket.rs`), so the remote session is `CallCtx::websocket` — `MethodScope::OPERATOR` — but `Principal::Peer(local)`. The workspace handlers then use `principal`/`peer_id` as authority rather than the connection mode:

- `AnswerRequest` (`workspace/rpc.rs`): `(Some(peer), None)` returns “a peer answers on behalf of its thread.” A user watching a remote thread in desktop/TUI and answering its permission request fails.
- `LaunchThread` (`workspace/thread.rs`): any `Principal::Peer` sets `parent_environment = Some(caller)`. For a proxied user launching a child of a *remote* thread, the parent is not required locally, `share_attachments` is skipped, and the client's `children` filter hides the child because `parent_environment` names the user's environment.

The genuine peer path is distinct: `delegation: true`, `CallCtx::peer`, and the `x-viz-peer-rpc` header. Only `Principal` is checked.

**Proposed shape.** Authority is `ctx.scope` (or one `delegated: Option<&str>` derived from it). `principal`/`peer_id` are identity only. A proxied operator is OPERATOR; a peer link is PEER. `parent_environment`, `AnsweredBy::Agent`, and the `Asker.parent` filter (`workspace/requests.rs`) must all derive from that one bit. Add `CallCtx::delegated()`/`delegated_by()`; pass `ctx` or the delegated flag into `launch`/`answer`. In `launch`, replace `match &principal` with the delegated flag; a delegated peer still needs a parent, a proxied user gets the local-parent path. In `answer`, classify `(None, _) => User`, `(Some(_), Some(parent)) => Agent(parent), from=peer`, `(Some(_), None) => error`. Delete the `Principal::Peer` branches that imply delegation.

**Migration/risk.** A proposed migration `0003` clears `parent_environment` where the parent exists in the same DB: `UPDATE threads SET parent_environment = NULL WHERE parent_environment IS NOT NULL AND (parent IS NULL OR EXISTS (SELECT 1 FROM threads p WHERE p.id = threads.parent))`. That clears proxied-user rows while preserving peer-delegated rows (the parent lives on the peer). Provenance is inferred from parent existence, so existing rows need separate validation before any rewrite; a deleted parent leaves a stale value, but the child is unreachable anyway. Assumptions: the local socket is trusted, `x-viz-peer-rpc` is the only delegation bit, and a proxied session is the local user. Falsified if a proxied frontend is intended to act as a peer — but desktop/TUI are the user's clients. Test pure `answerer(scope, peer_id, on_behalf_of)` and `parent_environment(scope, peer_id)` matrices plus the local `acp_smoke`; end-to-end needs a second server (peer config currently requires SSH).

#### NET-2. The pre-session `hello` is a second handshake; the upgrade already carries every field

**Impact:** redundant route/version/identity trampoline and a second place to get authority wrong. **Confidence:** proven.

The upgrade authenticates `x-viz-peer`/`x-viz-environment` and sets `x-viz-peer-rpc` for delegated peers. Then a second handshake repeats route selection and version/identity: `read_hello` with a 10s `HELLO_TIMEOUT`, `Route::Handshake`/`MethodScope::HANDSHAKE`, `HelloRequired`, `hello already sent`. The proxy's `connect_peer` sends its own hello to the peer; the client's hello was consumed by the local `read_hello`, so after the 101 the client's first frame is discarded and the proxy's hello is returned. The client repeats this in `exchange_hello`/`Transport::connect` and `Client::connect`.

The `hello` carries only `{protocol, environment}` plus response `{version, environment, host}`. Every one is upgrade data: the target chooses local vs proxy before the socket; the protocol gates the schema; source/destination are already headers; host/version can be response headers.

**Proposed shape.** Upgrade = identity, mode, source, target, version. Session = normal RPC dispatch only. Watch = baseline + revisioned deltas. Proxy = byte forwarding, no semantic translation. Use headers `x-viz-target` (requested environment), `x-viz-environment` (source), `x-viz-peer`, `x-viz-protocol`; response headers for environment/protocol/host. The server's `connect` calls `local_session` immediately; a proxy target dials the peer after the 101 and forwards the client's first request (on dial failure, answer that request with a typed error). Delete `HelloParams`, `Hello`, the `hello` method, `HANDSHAKE`, `Route::Handshake`, `CallCtx::handshake`, `read_hello`, `send_hello`, `HELLO_TIMEOUT`, `HelloRequired`, `hello already sent`, `connect_peer`, `exchange_hello`, and the `Hello` in `Client`/`Session`; schema loses `hello`.

**Staged cut.** Add `x-viz-target` and a target check in `Transport::connect` (currently checks only `peer.destination`); keep `hello` as a normal `OP_PEER` method; delete the local `read_hello`/`send_hello`/`HANDSHAKE`/`Route::Handshake`/`connect_peer` special lane; the proxy forwards the client's hello to the peer and answers with the peer's response. Client: `HelloParams` keeps `protocol`, loses `environment` (target is the header), `exchange_hello` remains.

**Behavior/risk.** Local/peer routing, `ListEnvironments` interception, byte tunnel, content lane, and peer dialing are preserved. The server no longer gates the protocol pre-session (the staged cut restores the gate with the header); the 10s hello timeout becomes the 40s socket idle; a non-hello first frame is accepted in the staged cut. Verify a target header success, a nonexistent target failure before the 101 (or with the first request's error), a mismatched protocol rejected at upgrade, and no `hello` in the schema. Peer path needs a test transport; `acp_smoke` covers local/reconnect.

#### NET-3. `ThreadState` re-owns `ThreadSummary` metadata

**Impact:** two status/placement authorities; a per-watch Git read; TUI status transitions driven by a different source than the sidebar. **Confidence:** proven.

`ThreadSummary` and `ThreadState` both carry `status`, `harness`, `project`, and `worktree`. The state is built by `state_row` with `worktree: None`, then `state()` resolves it with `thread_worktree`. The summary is built separately and resolves the same worktree branch, batched by unique path. `ThreadSnapshot` is only `{page, state}`, so the open thread's metadata is the **state**, while the list's is the **summary**. The two arrive on separate channels (`ThreadChange::State` and `WorkspaceChange::ThreadUpsert`), and `state.status` drives TUI status transitions and flashing.

**Proposed shape.** The summary owns thread metadata; `ThreadState` owns runtime only (`cwd`, options, commands, attachments, usage, live, requests, queue). A `ThreadSnapshot` carries the summary once plus the runtime, so the open thread has a baseline; the state delta stops carrying metadata; `state()` no longer performs a per-watch `gix` read.

**Deletes/risk.** Delete `ThreadState.{status, harness, project, worktree}`, the corresponding `state_row` construction/return, and `state()`'s `thread_worktree`. Add `summary: ThreadSummary` to `ThreadSnapshot` (or have the client read the replica summary; the snapshot field avoids ordering gaps). Update open-thread reads in TUI/desktop and fixtures. Preserved: wire summary, runtime, all displays. Changed: the open thread's status/harness/project/worktree come from the summary; the TUI status transition moves to the workspace upsert; one `gix` read per watch disappears. Assumption: every watched thread has a workspace summary and the session subscribes to the workspace before the thread. Falsified by a watch-only client with no workspace snapshot or a filtered list; the snapshot summary is the fallback. Smallest cut: add the snapshot summary and delete `harness`/`project`/`worktree` from the state; open-thread views read the snapshot summary; leave `status` for a second cut.

### 3.5 Composer, submissions, and draft state

#### CMP-1. TUI submissions have no identity

**Impact:** failed sends lose prompts/attachments; a dropped response can duplicate a run; a stale launch can hijack the open thread. **Confidence:** proven; desktop already implements the fix.

`App::submit` clears the editor and removes attachments, then emits a `Job` without any submission identity (`app/mod.rs`). `launch` hardcodes `request_id: None`; `send_job` does the same (`lib.rs`). Every transport error becomes `Outcome::Failed`; `on_failed` only restores plain text for `"launch"` and does nothing for `"send"`, so a failed send loses the prompt and attachments. `send_job` stages attachments before the RPC, so failure also leaves them server-side with no local reference. `Outcome::Launched` unconditionally sets `self.thread` even if the user started `/new` or switched while the launch was in flight.

Desktop already solves this: `viz_client::core::submission` defines `Submission`, `SubmissionKey`, `fingerprint`, and `SubmissionOutcome`; desktop stores pending submissions, sets `request_id`, maps `Closed` to `Unknown`, and only switches if its draft still owns the selection. The server dedups launches in `launch_requests` and sends in `runs.request_id`.

**Proposed shape.** Every composer submission gets a `SubmissionKey` before staging: active environment + target + generated id, plus a `fingerprint` of the wire parameters. Keep `PendingSubmission { target, draft, attachments }` until `Created/Sent/Rejected`; on `Unknown` or reconnect, replay with the same key. `Outcome::Launched` applies only if the pending launch still owns the open target; otherwise ignore it.

**Deletes/risk.** Delete the `request_id: None` construction, the global `pending_prompt` and `launching` as authoritative state, the `on_failed("launch")` special case, and direct selection writes in `Outcome::Launched`. Replace `Job::Launch`/`Job::Send` payloads with keyed submissions; keep `pending_prompt` only as a derived display for the active key. Full draft and attachments are restored; retries are idempotent; stale launch results no longer steal the UI. Keys must be scoped to environment; fingerprint before attachment staging changes ids. A failed launch after attachment upload may leave an unreferenced lease until expiry; better than losing the draft, and cleanup should follow the existing lease policy. Test a pure `SubmissionStore`: submit, map `Closed` to `Unknown`, assert the same key is reused; resolve an old launch after `/new` and assert the target does not change.

#### CMP-2. Draft synchronization and round-trip are implemented twice, and the TUI degrades the wire draft

**Impact:** cross-client data loss of refs/launch state; offline quit loses drafts; duplicate retry/fence logic. **Confidence:** proven. This consolidates findings from the composer, TUI-persistence, and cross-stack reports.

TUI loads `draft.prompt.display_text()` — flattening every ref to its label — and saves `Prompt::new(text)`, so after any edit/reload every `@file`, `$skill`, `^model`, `&thread` reference becomes literal text. A desktop draft can be silently degraded by opening and editing it in the TUI. TUI has a second encoder, `completion::encode_prompt`, duplicating `core/codec.rs` (escaped links, attachments, anchor ordering). Desktop decodes the server prompt into `DraftData` with stable pill ranges and encodes with `codec::encode`.

Draft sync itself is duplicated. TUI `DraftSync` owns `slot`, `synced`, `due`, `writes`, tickets, snapshot merge, remote upsert/removal, and replay. Desktop duplicates the same concepts in `state::drafts` and `state::cache::local.draft_writes`. Only wire types and acknowledgment were shared in `15f09e9`; policy remains duplicated. The divergence is observable: on a non-`Closed` save failure, TUI removes the write fence but leaves `synced` equal to the edited text, so a later leave/quit sees no difference and never retries. `save_draft_before_quit` only tries `draft_job()` and does not replay unacknowledged `writes`, so quitting offline loses the draft.

Pre-launch drafts are worse. TUI `load_launch_draft` finds a `DraftLaunch` but applies only `prompt.display_text()`; it never applies `placement` or `options`. `draft_job` rewrites the draft target from current TUI settings. A desktop launch draft with harness A, worktree W, and options can be silently converted to the TUI's current harness/checkout/options just by editing it in the TUI. Desktop's `new_thread_from` restores those fields; TUI has no equivalent state. Attachments are a separate limitation: desktop deliberately strips attachment pills, keeping bytes local.

**Proposed shape.** One UI-neutral `DraftSync` in `viz_client::core` owns: active `DraftTarget`, last acknowledged wire `Prompt`, dirty baseline, due time, ticket, and unacknowledged `DraftWrite`s. The UI supplies the current wire draft and applies returned remote drafts to its editor. The server remains the only persisted authority; the client machine only decides when to write and which echo to ignore.

Replace `DraftSync.synced: String` with the loaded `Prompt` plus a `DraftData`/launch-target sidecar. Remove `display_text()` from `load_draft`, `load_launch_draft`, and `sync_draft_from_snapshot`. Remove `Prompt::new(text)` in `draft_job`; encode from decoded `DraftData` with `codec::encode`. When loading a launch draft, retain the full `DraftLaunch` and save it back unless the user explicitly changes a field; explicit CLI flags win over restored settings. For submission of an untouched loaded draft, send the stored `Prompt` (or its codec equivalent); for edits, adjust stored ref ranges and encode. Keep `completion::encode_prompt` for newly typed completions, not as the draft restore path.

**Behavior/risk.** Preserve local-first typing, 350 ms debounce, fence/ticket ordering, “local attachments win over remote draft,” and not saving slash commands. Any non-acknowledged write remains dirty and is replayed, including on quit and reconnect. A TUI save no longer silently drops refs it cannot render; either preserve the wire prompt or mark the change dirty. The shared type must store the wire `Prompt`, not a rendered string; the TUI may intentionally degrade unknown refs but must do so explicitly. Mapping refs through arbitrary edits is the hard part; start with unchanged-text and label-preserving cases, then deletions. Existing drafts are read once and repaired; no migration. Launch-draft deletion is a separate client RPC, so a lost response can leave a stale pre-launch draft; atomic deletion would need the draft id in `LaunchThread`. Tests: desktop → TUI edit → desktop round trip with file/thread/model/skill refs and launch harness/worktree/options; write A at rev 4, ignore remote B at rev 3, ack 4, apply C at rev 5; fail a write and verify it remains dirty and retried; offline quit. Smallest cut: load a server thread draft with refs, insert text, assert the saved `Draft` still has refs; then assert launch target fields.

#### CMP-3. A broader shared composer session: draft data, history, and completion

**Impact:** ~600 lines of duplicated policy; TUI recall cannot restore pills; completion behavior already differs. **Confidence:** proven duplication; the consolidation is a design proposal.

A draft is one server `Prompt` keyed by thread or launch target, and README promises drafts are shared between desktop and TUI. Desktop preserves typed refs through that format; TUI does not. Beyond CMP-2:

- History diverges: TUI stores a global plain-text JSONL, reloaded across all threads; desktop derives per-thread history from transcript plus an in-memory pending list. TUI recall cannot restore pills; desktop can.
- Completion policy is duplicated: desktop has `CompletionState` + `Token`/`Choice`, fuzzy ranking and thinking overrides; TUI has its own state machine and prefix ranking. They already differ on dismissal and command matching.

**Proposed shape.** `viz_client::composer` owns pure `DraftSession`, `PromptHistory`, and `CompletionMachine`:

- `DraftSession { target, DraftData, fenced DraftWrite, save policy }`; `shareable()` strips only local attachment pills; `codec::encode/decode` is the only wire path.
- `PromptHistory` is per-thread; entries are `{text, pills}`, capped, with cursor/stash state.
- `CompletionMachine` is `state + event -> effects`, using `rune::machine::{Effects, Attempt, Seq}` (already at the pin), with `Ticket` fencing file, thread, skill, and model search.

The UIs remain editors: desktop applies results to `TextEdit` + `Mark::Pill`; TUI applies them to `Editor` + mention ranges. The client model never names `rune` or ratatui.

**Deletes/behavior.** Roughly 600 lines: TUI `history.rs`; `editor.rs` history; `app/draft.rs` sync/load; `completion.rs` encoder/duplicated state; desktop `state/drafts.rs` except launch mapping; `state/cache.rs`; `state/composer_state.rs`; `composer/ops.rs` history and pending paths. Preserve 350 ms debounce, fence/ticket ordering, local attachments winning, and not saving slash commands. Deliberate changes: TUI refs survive reload; TUI recall becomes per-thread and restores pills; desktop pending recall no longer disappears on restart once server history is authoritative. TUI mentions are text ranges, not atomic pills; editing inside a label drops the ref exactly as `codec`/`mention_ranges` do now. Do not move text-editing/input semantics into the client; attachment bytes stay local. Smallest cut: replace only TUI `load_draft`/`sync_draft` with a `DraftData`-backed session using `codec::decode`/`encode`, mapping pills to mentions; test a `Prompt` with file, skill, model, thread, and attachment refs. Share `PromptHistory` next; completion last.

**Upstream at pin.** `opencode-rune` `features/mentions/src/wire.rs` uses one pure encoder; `features/composer-input/src/prompt_history.rs` has one `PromptHistory` with `capture`/`record_if_sent`; `features/composer-input/src/suggestions/machine.rs` has one `Saved`/`Active`/`Event`/`Effect`/`step` machine. Use that shape, not `rune-edit` (parley/text-widget-bound).

**Disagreement.** The parent synthesis would leave prompt-history behavior and overlay precedence out of the first cut: global TUI recall and per-thread desktop recall are different workflows. CMP-3 is the comprehensive consolidation; CMP-2 is the smaller draft-correctness cut. The document does not choose.

### 3.6 Harness catalog and selection

#### HAR-1. Clients second-guess the server's harness catalog and resurrect removed profiles

**Impact:** a model that loses a thinking level, or a profile the server drops, stays in the picker; client and server disagree. **Confidence:** proven.

`HarnessOptionsResult` returns only `options`; the server persists the learned profile before replying. `ListHarnesses` already calls `catalog.options(config, None)`, which annotates model choices through `with_model_profiles`, so the server list contains persisted profiles. Despite that, both clients merge responses locally: TUI `apply_harness_options`; TUI `retain_harness_effort` on every list; desktop `refresh_harnesses`; desktop `retain_model_effort` after `HarnessOptions`. `retain_model_effort` copies prior thinking into any matching choice with none, without the server's `accepts` check. A model that loses a level, or a profile the server intentionally drops, is resurrected forever.

**Proposed shape.** The server is the sole catalog authority. After a model-specific probe, return the updated `Harness` (or its complete options) from `HarnessOptions`; clients replace that harness entry. `ListHarnesses` remains a full snapshot. No client-side effort retention.

**Deletes/risk.** Delete `retain_model_effort` and `retain_harness_effort` (`viz-client/src/options.rs`), TUI `apply_harness_options` and its call, desktop `refresh_harnesses` retention and `spawn_harness_options` merge. Change `HarnessOptionsResult` to carry the updated harness, built after the catalog write. Newly probed thinking levels are preserved; removals become authoritative; stale levels previously kept by clients disappear. The response needs status/commands/icon plus options; ensure the returned harness is for the same environment; a client cache replacement must not clobber a newer `ListHarnesses` — use the existing request ticket. Test server integration: probe a model with thinking, assert the returned harness and the next `list_harnesses` both contain it; remove it from the catalog and assert the client replacement no longer shows it. Today the second assertion fails in both clients. Deleting `retain_*` without changing the RPC is attractive but wrong: newly probed levels would disappear until the next full list.

#### HAR-2. Harness choice has three resolvers, and clients show or launch different harnesses

**Impact:** desktop silently launches the first configured harness; TUI displays a harness it will not launch; project defaults are ignored by TUI. **Confidence:** proven.

With multiple configured harnesses and no server or project default, the server rejects an omitted harness (`no default ACP harness configured`), matching the config example. Desktop nevertheless resolves the first configured harness and sends it, silently launching a harness the user never selected. TUI resolves the first harness for display and model/options, but sends `settings.harness` (usually `None`), so the same visible selection fails at launch. With a project default, TUI still ignores it in `App::harness`; it displays the server default or first harness while the server applies the project default. Desktop displays and sends the project default. The same project therefore presents different harnesses/options depending on client, and the TUI's model picker can describe a harness the thread will not use.

**Proposed shape.** The server computes the effective launch harness from explicit choice → project default → server default; if none, the client shows “choose a harness” and does not launch. Clients display the server-computed effective default and never invent a first-configured fallback. Do not fix this by moving `resolve_harness` into `viz-client`; that leaves policy in clients and still disagrees with server launch. Expose an effective harness on `Project` or a launch-defaults read model.

**Changes/risk.** Delete `.or_else(|| runners.first())` in desktop `state/shell.rs`; delete `.or_else(|| self.harnesses.first())` in TUI `app/mod.rs`; make TUI consult the project default. Stop sending desktop's resolved fallback in `composer/ops.rs`; send the explicit draft choice and let the server apply project/server defaults. Use the project's effective harness in the TUI picker and model options. If the server exposes `effective_harness`, delete both client resolver chains. Sole-harness setups, explicit choices, and valid defaults behave identically; desktop no longer silently starts the first; no-default multi-harness setups prompt instead of half-succeeding. Users relying on the desktop convenience will notice; config docs and server behavior support requiring a choice. No schema migration if the server computes the field. Tests: two harnesses and no default (both return None); project default A (both A); desktop sends None while the server resolves A; keep the sole-harness test green. Smallest cut: remove both fallbacks and assert no effective harness when multiple are configured and no default exists.

### 3.7 Checkout, Git, and worktrees

#### CHK-1. Draft checkout intent is resolved in three layers; explicit Local is impossible in desktop

**Impact:** desktop can show “Current checkout” and create a worktree anyway; stale base branch; CLI has no Local override. **Confidence:** proven.

`Placement.worktree == None` is defined as “workspace default” on the wire, but the server resolves it from **project** settings: `launch_defaults` replaces `None` with `New` when `ProjectSettings.default_checkout == NewWorktree`. Desktop maps an explicit `Local` selection back to `None`, and renders `None` as “Current checkout.” A project with a New-worktree default advertises New; a new desktop draft starts `None` and displays “Current checkout.” On send, the omitted field reaches `launch_defaults`, which creates a worktree. Worse, selecting the already-checked “Current checkout” stores `None`, so there is no desktop path to force the local checkout under a New default. CLI has the same gap: `--worktree` only adds `New` and has no Local override. TUI does keep `Some(Local)`, but its picker also marks `None` as current, and its header can show the project branch while a New worktree will be created.

Desktop's New item injects `base: Some(project.branch)`. The server only consults `settings.base_branch` when `base` is `None`, so desktop silently bypasses the configured base. `project.branch` is a snapshot from `fast_head_branch` taken when the project snapshot is built; it is not updated by the Git watch. An external `git switch` leaves the launch base pointing at the old branch or a deleted branch. The branch picker displays the same stale value. TUI and CLI send `base: None`, so their launches follow server policy.

**Proposed shape.** Clients carry only explicit intent. `None` means “inherit”; `Some(Local)` means local; `New { base: None }` means server-chosen base. One server function resolves the effective target and base at launch. UI displays the effective resolution from `Project.settings` while the draft is untouched, but selecting Current stores `Some(Local)`.

**Edits/risk.** Delete the desktop Local-to-None special case; change `NewThread::new`/`set_project` semantics from “project's own” to “inherit”; resolve `None` through `default_checkout` for label/checked state; remove `base: project.branch.clone()` from the New item; stop displaying `project.branch` as the implicit base (show `settings.base_branch` or “project default”); remote-base toggling requires an explicit base or server-provided HEAD; delete the server base-filling block (`decisions/projects.rs`), leaving `place()`/`base_branch` as the sole base authority; add a Local override to the CLI or make `--worktree` an explicit enum. Existing drafts with `worktree: None` previously meant Local for desktop/CLI; after the fix `None` means inherit, so upgrading a draft in a default-New project changes its launch target. Migrate old drafts to `Some(Local)` on read or accept the one-time change explicitly. Tests: project default New; launch with `Some(Local)` and `None`; assert Local stays at project root with no worktree and None creates one; desktop scene default-New untouched shows New; choosing Current stores `Some(Local)` and save/restore preserves it.

#### CHK-2. Git is treated as a filed-project property and a one-shot subscription, not a checkout property

**Impact:** a thread running in a Git checkout filed under a non-Git project loses Git status/changes/toolbar; a transient repository outage kills the subscription and the Changes panel loads forever. **Confidence:** proven.

Server `git_repository`/`git_status` discover from the thread's `cwd`; TUI watches every selected thread unconditionally. Desktop refuses to watch unless the **filed project** has `.git`, and the Changes panel and toolbar refuse to render for the same reason. A local thread can be refiled under a non-Git project without moving its `cwd`, and placement docs say filing and checkout are separate. The server-side Git calls would still work. `Project.git` itself comes from `fast_head_branch`, a fast path that can disagree with `Repository::discover` (for example, a symlinked `.git`), so the gate is lossy even without cross-project filing.

Liveness is separate but related: on a `Thread`/`Settled` change, `watch_checkout` rediscovers the repository; on error it sends `GitDelta(None)` and **breaks** (`server/socket.rs`). Desktop's `on_git_status` only stores `None` and keeps `git.watch`; `reconcile_git` then early-returns because the tuple is unchanged, and the Changes panel renders `loading_section` forever for a non-null project. TUI only logs `WatchGitFailed` and re-watches only on selection changes. Reconnect itself is handled correctly; the hole is repository loss while connected.

**Proposed shape.** Git capability belongs to the thread's checkout. The server advertises `git: bool` on `ThreadState`, computed by `Repository::discover(cwd)`, and clients subscribe whenever true, regardless of `Project.git`. A `WatchGit` subscription is durable until `UnwatchGit`, disconnect, or thread deletion. Repository loss is `GitStatus = None`, not terminal; the server keeps polling/rediscovering and sends a later status when the repo returns. `Project.git` remains a project-level hint for settings (“New worktree” availability) and project lists, never the gate for thread Git UI.

**Changes/risk.** Add `git: bool` to `ThreadState`; regenerate schema. Compute it in `Workspace::state` and thread-state delta paths from the same discovery used by `git_repository`. Desktop `git/actions.rs`: remove `model.project().filter(|p| p.git)`; gate on `thread_state.git` and use its `cwd`. Desktop Changes/toolbar gate on the checkout capability/status; the toolbar's move menu distinguishes the filed project from the checkout-owning project, labeling “Project checkout” when they differ and the thread is local. Remove the “Git status unavailable” toast for `NotRepository`. Server `socket.rs`: replace `break` with `Option<Repository>`/rediscovery poll; send `None` while unavailable and reopen the watcher when discovery succeeds. Alternatively `WatchGit` succeeds with `state: None` and retries; that removes the error path more completely but needs a watch job without a repository.

**Behavior/risk.** Normal Git projects unchanged; cross-project and symlinked-checkout threads show their real checkout; non-Git threads show no Git section; a transient outage becomes a recoverable `None`. Cost: one `Repository::discover` per thread-state snapshot; acceptable for the selected thread. Protocol change is additive; update server, client, TUI, desktop, schema together. A repository created externally in a previously non-Git directory will not update `ThreadState.git` until a state refresh; document that or re-evaluate on selection. Tests: thread in repo A, refile under non-Git B, `ThreadState.git == true`, `WatchGit` returns A's status; remove/rename `.git`, observe `None`; restore `.git` and create a change, observe a new status without a new `WatchGit` request. Keep `Project.branch`/`Project.git` and the lazy `ReadGitDiff`/bounded hunk split; deleting them would lose project-list/settings metadata or push large diffs onto every status delta.

#### CHK-3. Concurrent worktree creation races on generated branch and path

**Impact:** one of two concurrent same-title launches fails; user sees a failed launch although the other succeeded. **Confidence:** proven.

`worktree::create` lists branches, chooses a generated name, scans for a vacant path, then adds the worktree; no lock spans those steps. `create_branch` correctly fails when the ref already exists, but that converts the race into a failed launch. Launch and move both run this path inside independent tracked jobs; `TaskTracker` does not serialize them, and `Reservations` covers checkout removal and turns only, not creation. Two launches with the same title, or titles that slug to the same stem, both see no `viz/<slug>` and choose the same branch/path. One `add_worktree_from` loses; the same applies to concurrent `MoveThread` to New. Multiple clients, an agent issuing two delegated launches, or desktop plus CLI can overlap.

**Proposed shape.** Branch-name allocation, path allocation, and `add_worktree_from` for one common Git directory are a single critical section. Sequential behavior is unchanged: first candidate unsuffixed, later candidates numbered. Only concurrent candidates gain the numbered suffix instead of failing. Rollback remains: a failed launch discards only the worktree it created.

**Change/risk.** Add a creation guard keyed by `repo.identity().common_dir` to `Workspace` (e.g. `Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>`). Acquire it before `repo.branches` and hold through `add_worktree_from`. The cleanest placement is `Workspace::place`'s `New` arm so launch and move share it; pass the guard or move the create sequence behind a `WorktreeCreator` owned by the workspace. Do not hold it across the post-checkout hook/mark/rollback longer than necessary; after `add_worktree_from`, Git has reserved branch/path and the lock can drop. If multiple server processes can share one repository, a process-local mutex is insufficient; use a filesystem lock under the common dir or retry `available_branch`/`vacant` on branch-exists. Clean up guard-map entries when the last waiter drops. Test with a temp repository and two concurrent `create` calls for the same title, repeated with a barrier so both pass the branch listing; assert distinct paths/branches. Without the lock this fails intermittently; with it, deterministically. Add a `MoveThread` + `LaunchThread` pair. No migration.

### 3.8 Client navigation, commands, and overlays

#### UI-1. Thread visibility is decided independently by sidebar, palette, and resume

**Impact:** inconsistent findability and project counts; the same child thread appears in one surface and not another. **Confidence:** proven; the desired child policy is a bet.

The sidebar hides a child whose parent is live (`sidebar_outline.rs`); the palette includes children with no parent filter (`palette.rs`); TUI `/resume` excludes every child (`app/options.rs`). Project counts skip children, settled, and archived; the sidebar can show settled/children depending on parent state, so the count has no single documented meaning. Shelf priority sorting and visibility are rederived in `SidebarOutline::derive`, `sidebar_positions`, `nth_visible_thread`, and TUI resume sort. Project→name→branch context is built separately for palette and resume.

**Proposed shape.** `viz_client::workspace::ThreadQuery { environment?, project scope, shelf set, lifecycle, parent scope, text, sort, limit }` returns `ThreadRow`s with one `ShelfGroup`. Surfaces choose scopes explicitly:

- sidebar: `ParentScope::TopLevel`, shelves Working/Active/Settled;
- palette: `ParentScope::All` (or TopLevel + `Delegated` section);
- TUI resume: `TopLevel`, tabs mapped to shelf/lifecycle;
- counts: the same query with the sidebar's scope, not a second predicate.

One `build_thread_rows` owns name/branch/project context; surfaces only format rows and render focus.

**Deletes/behavior.** Roughly 200 lines: sidebar outline filter/sort/count loop (leaving draft-preview formatting); palette thread block; TUI resume predicates/sort (leaving `resume_item`); collapse `nth_visible_thread`/`sidebar_positions` onto query rows; delete `rank_threads_and_tasks`' private child/project filtering in favor of a `Mentionable` query plus title ranking. Preserve shelf order, project grouping, and palette full-text ranking. Deliberate change: one explicit child policy. Recommended: navigation surfaces show a child only under its parent (or in a `Delegated` section); palette search does not silently surface a second copy; TUI resume gains a `Delegated` tab or keeps `TopLevel` explicitly. Do not preserve three accidental policies. Bet: users expect a thread findable in palette/resume/sidebar to be findable consistently. Falsified by a design note that delegated children are reachable only from their parent; then encode `TopLevel` everywhere and make the exception explicit. Smallest cut: extract `thread_matches(query, thread, workspace, environment)` and use it in the four call sites, keeping sorts/formatting local. Test one fixture with parent, live child, archived child, settled thread, project and no-project across each surface's count and rows.

**Upstream at pin.** `opencode-rune/features/switcher/src/entries.rs` has one `entries()` builder over thread/project/command data; `features/switcher/src/lib.rs` `SwitcherMode` selects projections; `view.rs` is a renderer only.

#### UI-2. Commands are three partially overlapping tables

**Impact:** different availability/labels per client; desktop composer and palette disagree; docs are a fourth copy. **Confidence:** proven; whether desktop composer should gain slash commands is a bet.

Desktop has 14 palette commands with labels/availability duplicated in `state/palette.rs`, dispatch in `palette/actions.rs`; only three builtin composer slash commands (`New`, `Model`, `Compact`). TUI has 27 builtins (`commands.rs`), a separate description/name/alias table, separate dispatch, and 20 `HOTKEYS`. The desktop shortcut sheet lists a third subset. Desktop palette can settle/read/archive/delete/stop a thread; the desktop composer cannot run those commands, while TUI can. The TUI command switcher executes locally; desktop palette execution is a different match. README is a fourth copy of the command list.

**Proposed shape.** `viz_client::commands::{CommandId, CommandSpec}` static table with `title`, `description`, `slash`, `aliases`, `section`, `order`, `surfaces`, and a pure `availability(&CommandContext)`. Each UI has one exhaustive `match CommandId` dispatcher; no closures in the client. Palette rows, slash completion, and shortcut sheets consume specs. Desktop chords stay in `state/chord.rs` mapped from `CommandId`; terminal keys stay in TUI — do not force one key abstraction across GUI and terminal.

**Deletes/behavior.** Roughly 400–450 lines: desktop palette table, composer builtin metadata, TUI command table/descriptions/aliases (keep parsing/completion), `HOTKEYS` metadata, `run`'s per-command labels, footer shortcut array. Replace `PaletteCommand`/`Builtin` variants with `CommandId`; keep action bodies. Preserve all existing commands and palette ordering. Deliberate decision: either desktop composer gains safe shared slash commands (`/new`, `/model`, `/compact`, `/settle`, `/archive`, `/read`, `/stop`) or `surfaces` explicitly excludes them. Bet: users expect the same command names in both clients; falsified if desktop's composer is intentionally harness-only beyond three builtins. The catalog still removes duplicate labels either way. Risk: TUI currently accepts an explicit switch regardless of `/compact`; preserve that shadowing rule in the shared parser. Palette commands can depend on desktop-only state (`Inspector`, `Sidebar`), so `surfaces` must be exact. Slash argument hints differ; keep one `hint` per command and let the harness source override. Smallest cut: share metadata only for commands already in both clients, keep both dispatch enums, and have desktop `/` completion plus TUI slash completion consume the same specs. Test unique names/aliases, harness shadowing, and exactly one handler per `CommandId` per declared surface.

**Upstream at pin.** `opencode-kernel/src/commands.rs` has `CommandEntry` and `CommandRegistry` unifying palette/slash/shortcut metadata; `CommandTitle::resolve`, `when`, `hidden`, `slash`, `section` are the right fields. Do not copy its closure-based `run`: UI effects belong in the UI dispatch.

#### UI-3. Overlay precedence is hand-maintained and incomplete

**Impact:** some overlays don't block; Escape closes four things at once or the wrong thing; adding an overlay requires editing several lists. **Confidence:** proven; ranked last by its auditor as architecture hygiene, not a demonstrated user bug.

Desktop overlay state is spread across `Model` and precedence is hand-maintained. `has_blocking_overlay` lists only five surfaces while at least ten exist (`sidebar.edit`, `sidebar.info_menu`, `sidebar.hover_card`, `sidebar.env_menu`, `composer.completion`, `composer.model_menu`, `composer.open_picker`, `composer.lightbox`, `timeline.file_preview`, `git.popup`, palette). `palette_open` manually clears four surfaces. Two overlapping dismiss lists exist (`SidebarState::dismiss_overlays` and `sidebar_dismiss_transient`). Escape is handled in at least five branches (desktop, pickers, completion, TUI). TUI precedence is an implicit `if pick > answering > editor` chain; completion sits inside the editor; adding an overlay means editing the chain and Ctrl+C logic.

**Proposed shape.** A small `OverlayStack` holds only precedence, not duplicate content:

```rust
enum OverlayId { Palette, Picker(Picker), Menu(Menu), Dialog(Dialog), Completion, Filter, HoverCard, Lightbox, FilePreview, Requests }
```

`top()` decides blocking/escape; `open()` pushes and drops only incompatible lower layers; `dismiss_top()` is the one Escape/outside-click path. Widget state remains where it is; Rune's `.modal`/`.focus_return` continue to own focus. TUI gets `Mode::{Pick, Request, Completion, Editor}` stack; `key` dispatches to `top`.

**Deletes/behavior.** Roughly 80–120 lines: `has_blocking_overlay`, Escape branches, the two dismiss lists, manual clear in `palette_open`, TUI branches and `interrupt_key`'s `pick.take()` special case. Preserve every overlay's content and focus. Deliberate change: Escape closes exactly the top dismissible layer instead of `sidebar_dismiss_transient` clearing four at once. If a group should close together, model it as one `OverlayId` group rather than a second Escape branch. Risk: Rune modal capture may prevent some keys reaching the global handler, so the stack must be updated by the same open/close handlers. Add debug assertions that at most one blocking overlay is open. Smallest cut: add `Model::overlay_top()` and `Desktop::dismiss_top()`, replace `has_blocking_overlay` and Escape branches, assert open/close symmetry per overlay. No widget/rendering changes.

**Upstream at pin.** `opencode-kernel/src/overlay/stack.rs` has `OverlayStack` and event/effect separation consumed by a dispatcher; Rune's kit has `Popover`/`Menu`/`Dialog` focus machinery but no stack, so this should be a viz-owned type, not an upgrade.

### 3.9 Transcript, diffs, and live state

#### TR-1. Collapse live and committed transcript into one ordered fold

**Impact:** ~300–400 lines of reconciliation and two rendering paths; identity is already guaranteed by the wire. **Confidence:** proven; the protocol already has `TranscriptFold` doing most of it.

The wire contract guarantees `TranscriptEntry.key` is stable from first live appearance to commit; `order` recovers start order. Tool updates revise the original entry in place and also publish `ToolUpdate`; committed page reads exclude `tool_update` rows, so clients apply patches, not render rows. Partial content and virtualization are load-bearing (`Entry.full`, `ContentRequest::GetEntry`, `bound_tool_content`, desktop `virtual_rows`).

The client nevertheless maintains two collections plus reconciliation state: `LiveEntryMeta`, `acp_partial`, `live_meta`, `live_turn`, `committed_turn_tools`, `acp_text_index`, `leading_raw`, and `LeadingPrefix`. `apply_live_delta` scans live metadata by key, upserts, sorts, then manually merges a committed prefix into the live head. Commits prune the live tail by comparing committed text indexes and tool IDs. Displayed history is a special slice that hides the committed item merged into live. Consumers re-handle the split: desktop's `turn_items` chains `displayed_history` and `acp_partial`; TUI renders `0..history_len` then appends live rows. Meanwhile `viz_protocol::TranscriptFold` already folds ordered entries, applies `ToolUpdate` in place, and indexes turns in ~120 lines (`viz-protocol/src/fold.rs`), but is used only by MCP `thread_read`.

**Proposed shape.** One ordered item list. Each item has the stable transcript key/message key; live and committed updates use the same upsert path. Adjacent text/thought segments with the same `message` append to the existing prose item; a committed entry with the same key replaces/updates the live item in place. `LiveDelta.remove` removes uncommitted keys. A tool update targets a committed entry id and replaces that row; a commit for a live tool key removes the live flag. Run boundaries use a stable run id, not an `acp_start` index. Display coalescing is a pure projection over the item, so Markdown is parsed after coalescing.

**Deletes/behavior.** `LiveEntryMeta`, `acp_partial`, `live_meta`, `live_turn`, `committed_turn_tools`, `acp_text_index`; `reconcile_live_after_commit`, `refresh_leading_live_text_prefix`, `upsert_live_text/entry`, `replace_or_push_live`, `retain_live`, `sort_live_entries`, `displayed_history`; most of `apply_live_delta`/`sync_acp`; `leading_raw`/`LeadingPrefix`/`build_prepend_prefix`; desktop/TUI history splits. Rough range `fold.rs:56-399`, `453-582`, `600-609`; net ~300–400 lines, with `TranscriptFold` as the base. Preserved: streaming text, tool settlement, plan/compaction revisions, prepend, reconnect snapshots, pending prompts. Changed: committed text is no longer physically merged into the live buffer; projection merges it; live item keys become the wire/message key instead of synthetic `acp-{turn}-{id}` keys; run summaries scan one list. Risk: `TranscriptFold` has no live streaming; do not put ephemeral draft state into `viz-protocol`; tool id vs entry key mapping and `ToolUpdate` targeting need care; live turn replacement must remove stale uncommitted rows. Tests: stream → commit same key renders one row; fenced Markdown split across two segments; tool update after commit; prepend mid-turn; steer while live. Smallest cut: add a pure `rows()` projection over `(items, acp_partial)` and port TUI first; feed a live text segment and its committed entry with the same key, assert one row and no jump; then move live writes into `items`; desktop follows once run boundaries use the merged list.

#### TR-2. One `FileDiff` model; delete parallel diff caches and Myers passes

**Impact:** unsound desktop diff cache can display stale content; TUI recomputes a diff every render; desktop cannot show checkout review. **Confidence:** proven for the cache unsoundness and duplicate computations.

`ToolDiff` sends full `old_text`/`new_text` plus line stats; the server computes stats with Myers and trims leading/trailing context into `skip` (`entry_wire.rs`). Desktop then computes `rune_kit::diff::FileDiff::between` again and caches it in `TimelineRows.tool_diffs` under `ToolDiffKey { status, count, bytes }` (`timeline/mod.rs`). TUI computes a third diff with `similar::TextDiff` on every render of a changed item (`render.rs`). The desktop cache is unsound: `ToolDiffKey` omits path and content, so a `ToolUpdate` with the same status, file count, and byte lengths but different lines — or a changed path — returns the stale `FileDiff`. The server revises tool entries in place, so this is reachable.

The checkout side is the inverse: `GitFileDiff` already carries hunks, line kinds, and starts (`protocol/git.rs`), but TUI flattens it to text with `viz-client::git::patch_lines`; desktop never requests `ReadGitDiff`, so it cannot render checkout diffs through the same model. `rune-kit` already has the right pure model: `FileDiff` with hunks, old/new line numbers, word `changes`/`pair`, `no_newline`, expandable text, and `patch()`.

**Proposed shape.** One `FileDiff`-shaped document is built once where the diff is known and stored on the row that owns it. Tool rows own `Vec<FileDiff>`; checkout files convert `GitFileDiff` hunks into the same type (no Myers required). Rendering, copy-patch, line navigation, and word highlights read the document. Full file text comes from the content plane/file preview, not a second diff cache. If tool diffs must remain raw `old_text`/`new_text`, build the document at `project_tool` and invalidate by a content revision stored on `ToolRow`, never by a size heuristic.

**Deletes/risk.** Desktop: `tool_diffs`, `ToolDiffKey`, `diff_signature`, `sync_tool_diffs_range`, `rebuild_tool_diffs_all`, the cache calls in `sync_rows`, and `projected_diff`. TUI: `diff_lines` and `to_unified`/`patch_lines`/`PatchLine*`. `similar` can shrink to only `ToolDiff::line_stats` until the wire is structured. Add `diffs` to `ToolRow` and populate it in `project_tool`. Rough deletion: 250–300 lines plus one cache family. Preserved: line numbers including `skip`, added/removed counts, word highlights, copy patch, binary/submodule markers, open-file action. Changed: no duplicate Myers/caches; desktop can render checkout review by requesting the already-structured diff. If the model is extracted from `rune-kit`, its `Rc<Source>` must become `Arc` or store no whole text, because `ToolRow`/`Transcript` may cross async boundaries. Path quoting must remain byte-compatible with `patch_lines` for copy-patch. `ToolDiff` old/new and `GitFileDiff` hunks have different provenance; cover ACP fidelity, CRLF, unterminated final lines, and word pairing. Moving computation to the server would shrink wire/client CPU further but requires rewriting durable `entries.data` JSON or recomputing old rows; do not make it the first cut. Smallest cut: extract the pure model, add `ToolRow.diffs`, switch desktop's `file_diffs_inspector`, delete the desktop cache/`projected_diff`. Test a modified file with `skip`, a new file, and two tool updates with identical byte/status counts but different lines.

#### TR-3. Virtual-row version advances on render churn, not key changes

**Impact:** every streamed token on a long transcript forces a full rekey; fold toggles rebuild all prefix rows; jumps scan the list. **Confidence:** proven; the rekey cost still needs measurement.

`TimelineRows.version` increments on every sync, including a single streaming token, status change, or busy-clock tick (`timeline/mod.rs`). `render_version` hashes that version plus theme, copied key, open plan menu, wrapped-code list, media, task/attention state, and `clock_ms()/500` while busy, then passes the single hash to `virtual_rows_version` for the whole list. Rune's contract says that version is only for reordered/replaced/changed keys; a changed version forces the full rekey path. Thus every streamed token on a 10k-row transcript calls the key function for all 10k rows, despite stable row keys. Separately, any fold toggle clears all `prefix_rows` and re-pushes every prefix turn, and `message_row` re-runs `turn_specs` plus a full item/group scan to resolve a search/URI jump.

**Proposed shape.** A row-key generation advances only when the key sequence/order changes: prepend, fold-driven inserts/removes, scope reset. Streaming text and tool updates change per-row content, not the version; `rune::memo` per row keys on row revision/theme/copy/wrap. Use `virtual_rows_append_only` for pure tail growth. A fold toggle rebuilds only the affected turn's row span; navigation reads a precomputed `entry/message key -> row + fold selectors` index maintained with the row list.

**Deletes/risk.** `render_version`, `TimelineRows.version` and assignment, the fold full-clear loop, `message_row`'s scan. Rough deletion 120–170 lines, replaced by a generation field, a per-row memo dependency tuple, and a small index. No visual change intended; streaming, fold state, scroll anchoring, and navigation selectors stay identical. Rune key-generation assumptions are subtle: prepend with stable keys still changes the index/key list, so bump the generation there; a fold that changes the visible child set must bump it. If `virtual_rows_version` is stale on an in-place key change, Rune debug builds warn and rows keep old keys. Test with a 3-turn fixture and counters: one live delta reads only tail keys; theme toggle reads zero extra keys; folding turn 2 rebuilds only turn 2; prepend preserves first-turn identity and scroll anchor. Smallest cut: bump a dedicated `rows_generation` only in `rebuild_all`/prepend/fold structural changes, pass it to `virtual_rows_version`, move theme/copied/wrap/media/task/clock into each row's memo key, instrument key calls for one token before/after.

#### TR-4. Thread updates are split, and `State` can drop the live tail

**Impact:** a queue/question/status transition can lose streamed text and later apply deltas against the wrong base. **Confidence:** proven; a concrete TUI bug.

The wire separates `Append`, `State`, and `Live` (`protocol/stream.rs`). The doc claims entries are committed before the live tail updates, but that is not atomic on the wire. The server commit path calls `ws.changed` without a live delta when entries persist (`runtime.rs`). `refresh_watch` sends `Append` first, then `Live` or full `State` as a second delta (`socket.rs`). Broadcast live deltas are sent before dirty watches are refreshed.

The client compensates with `LiveEntryMeta.committed_prefix_len`, `reconcile_live_after_commit`, `refresh_leading_live_text_prefix`, `strip_committed_prefix`, and `displayed_history`. The TUI has a special hidden-item note path. Desktop calls `displayed_history` in several places. Concrete current bug: `ThreadChange::State(state)` only calls `set_state` in the TUI; `ThreadState` carries `live`, but `set_state` never syncs it into `Transcript`. `apply_live_delta` silently ignores append patches for keys not already present. Therefore a queue/question/status transition that sends `State` with a live tail loses that tail; later deltas apply against the wrong base. This is reachable: `refresh_watch` sends `State` whenever any non-live state field differs, and that state contains `live`.

**Proposed shape.** One watched-thread revision carries one authoritative tuple: `(appended_entries, live_tail, full_state_or_none)`. The server applies the commit and computes the live tail under the same revision. The client applies the whole tuple in one `Transcript::apply` before rendering. If a client is behind, send a full `LiveTurn` or snapshot; never send an append that assumes a live snapshot the client may not have.

**Deletes/behavior.** Delete `committed_prefix_len`, `refresh_leading_live_text_prefix`, `strip_committed_prefix`, `displayed_history`, the hidden-note branch, and desktop `displayed_history` call sites. Replace `displayed_history` with a renderer rule: a live text suffix with the same `Segment.message` follows the last committed item without a block separator; the committed segment stays rendered, with no duplication or removal. Delete text-specific parts of `reconcile_live_after_commit`; keep pruning of live tool entries superseded by committed tool IDs. `ThreadChange` can remain internally split, but the observable update must be a batch: add `ThreadChange::Update { append, live, state }` or equivalent; update core, TUI, desktop, and schema together. Preserved: final transcript content, streamed text, tool pruning, reconnect recovery. Changed: no transient duplicate/missing suffix at a commit boundary; `State` is never applied without its live tail; one revision instead of three unrelated deltas. Risk: batching must not delay pure live streaming; emit pure live deltas immediately and batch only when a commit and live update already belong to the same transaction. Full-live fallback can be large, but the server already caps preview output; live terminal output is the expensive part, so avoid full snapshots on every append. Test a deterministic ACP fixture that streams more than `TEXT_RUN` (4 KiB), then commits; assert at every revision the message is neither duplicated nor missing a suffix; include a `State` transition carrying a nonempty live tail. Desktop `sync.rs` consumes the same protocol and must migrate in the same change. Smallest cut: add `sync_acp(state.live.as_ref())` in the TUI `State` arm and a test constructing `ThreadState { live: Some(...) }`; this fixes the immediate loss without committing to the protocol batch. Then add the batch and delete the merge machinery.

#### TR-5. ACP message and lifecycle identity is discarded, then reconstructed by heuristics

**Impact:** adjacent assistant messages of the same kind can merge; a removed plan row remains forever. **Confidence:** proven from ACP schema and code.

ACP `ContentChunk.message_id` exists and is documented as stable per message, with a changed ID meaning a new message (`agent-client-protocol-schema 1.21.2`). Viz drops it at `viz-acp/src/transcript.rs`; `chunk` coalesces only by `TextKind` and invents `Segment.message` from the first entry key. The session update channel coalesces adjacent chunks by kind without consulting IDs (`session/state.rs`). The client persists the inferred key in `Segment.message`, coalesces on it, and treats an empty message as a wildcard (`same_message`). Adjacent assistant messages of the same kind can therefore merge. ACP `PlanRemoved` is advertised (`interaction.rs`) but swallowed by the catch-all at `transcript.rs`; the plan row remains indefinitely.

**Proposed shape.** Message identity is `(turn, ACP messageId, kind)` when an ID is present. Encode it as a turn-scoped key, e.g. `acp:{turn}:{id}`, in `Segment.message`. Coalesce only when both sides have equal nonempty identity, or both omit it and the current fallback applies. `try_coalesce` must compare IDs before merging chunks; otherwise IDs never reach the fold. Plan removal is a tombstone keyed by ACP `planId`; the client removes the plan row rather than leaving stale state. Existing persisted synthetic keys remain valid; a marker/prefix distinguishes ACP-derived keys from legacy entry keys so legacy rows keep coalescing.

**Deletes/behavior.** Delete `same_message`'s empty-string wildcard, kind-only coalescing in `state.rs`, synthetic message-key construction in `transcript.rs`, and the plan update-only path; add a `PlanRemoved` body/tombstone and remove the row. Preserved: harnesses that omit message IDs, legacy stored entries, normal single-message streaming. Changed: adjacent same-kind messages split correctly; a removed plan disappears. Risks: harnesses may reuse IDs across turns — scope by turn; an ID may appear after a prefix of ID-less chunks — choose a deterministic transition rule and test it; `PlanRemoved` only arrives when the capability is advertised. Extend `crates/viz/tests/fixtures/echo_acp.py` to emit two `agent_message_chunk` groups with distinct `messageId`s and a `plan_removed`; assert two blocks and no plan row. A `viz-acp` unit test can cover the fold without a server. No DB migration: `Segment.message` remains a string; a new `Body` variant is additive JSON. Smallest cut: `chunk` accepts `message_id`, sets `Segment.message` from it, and `same_message`/`try_coalesce` compare it; add one fold test with two IDs. Do not remove plan support entirely; it is a useful rendered surface and would be feature loss, not simplification.

### 3.10 TUI terminal strategy

#### TERM-1. The inline renderer is caught between native scrollback and an app-owned document

**Impact:** resize/thread switch/toggles destroy terminal scrollback even though the app keeps a full document; “not truly native, not a complete in-app scrollback.” **Confidence:** proven; the desired tradeoff is a product bet.

`Screen::render_into` compares the entire document and falls back to `full_render` on reset, resize, resume, or any change above the viewport (`terminal.rs`). `full_render` emits `Clear(Purge)` + `Clear(All)` + `MoveTo(0,0)`, so scrollback is destroyed on thread switch (`reset_screen`), resize, `Ctrl+O`/`Ctrl+T` affecting earlier rows, and resume after external editor/suspend. The TUI retains a full document and rebuilds it: `History`, `older`, `AnchoredNote`, `ItemCache`, `render_rows`, `view::document`, `final_transcript`. The renderer plus its VT100 simulator is roughly 600 lines in `terminal.rs`, plus approximately 250 lines of document/cache/history machinery in `transcript.rs` and `view.rs`.

**Proposed shape.** Split the authorities:

- **Settled scrollback** is append-only: encode rows once, emit OSC 133 marks, never revisit.
- **Live viewport** is the only app-owned region: current live turn, editor, requests, status, picker, footer; diff only that region and place the cursor there.
- **History pagination** loads oldest-first into a bounded buffer, then writes the whole page once; no `prepend`, no scrollback rewrite per page.
- **Finality contract:** do not append a settled row while it still has pending hydration or a `Continued` marker. For small trimmed entries, fetch the full body before appending; for oversized entries, print the preview plus a stable “open full” affordance, or use an explicit transcript pager.

**Deletes/behavior.** `terminal.rs`: `Screen` diff engine, `previous_lines`, `viewport_top`, `max_lines_rendered`, `full_render`, `diff_render`, cross-document `position_cursor`; tests replaced with append-writer tests. Keep `RenderedRow`/`encode_rows`, `write_rendered_row`, raw mode/modes, panic hook, and a small live-viewport cursor writer. `transcript.rs`: `EntryCacheKey`/`ItemCache`, notes/caches, `History`/`older`, `render_rows`, `render_notes`. Keep `append` side effects, `live`, `hydrate` plumbing. `view.rs`: replace `document`/`final_transcript` with `live_viewport(app, width)` and `settled_rows(app, width)`. `app/mod.rs`: remove the purge path; toggles operate on the live viewport/future output. Preserved: native scrollback, selection/copy, OSC 133 jump marks, OSC 7501, synchronized output, streaming, bracketed paste, focus reports, kitty keyboard, suspend/resume, exit without chrome. Deliberately changed: resize no longer reflows already printed rows (matches shell; a visible TUI regression for users who resize frequently); `Ctrl+O`/`Ctrl+T` no longer rewrite prior scrollback (keep a transcript pager/overlay or document that toggles affect live/future only); thread switch leaves the previous thread in scrollback unless explicitly cleared (separator + `/clear`, no silent purge); opening a thread may wait for initial history rather than printing pages progressively.

**Risks/verification.** Biggest risk: settled entries are not all immutable today. `EntryData::Continued` and `full: Option<u64>` mean a visible row can later gain its real ending; append-only must delay printing until hydration completes or accept a preview in scrollback. Test both small and oversized entries in a real terminal and in tmux/kitty/xterm: scrollback remains after resize, after toggle, after thread switch with no explicit clear, and after returning from `$EDITOR`. Keep a SimTerm test proving `Clear(Purge)` is never emitted after the first frame and that a pre-existing shell marker line survives; delete/replace the test pinning retroactive re-render. Smallest cut: one thread with one committed prompt + text + tool and no pagination/hydration: render settled rows through an append writer, keep the existing `Screen` for live chrome only; SimTerm draw/resize/toggle asserts shell marker remains and no `CSI 3 J`; extend to history after.

**Rejected alternative.** Alternate-screen full-window TUI with an in-app scrollback would delete the inline diff, purge, cursor math, and OSC 133 machinery, but breaks native terminal selection/copy and shell scrollback. It is the correct fallback if the product chooses in-app navigation over terminal-native behavior. Terminal-specific residue to keep: raw mode/mode toggles/panic restore, input decoding, terminal size, OSC emission, inline viewport cursor placement, paste/focus/kitty protocols. Transcript storage, item caches, history pagination, and live/commit reconciliation are not terminal-specific. Terminal *execution* in `viz-acp/src/local_io/terminals.rs` is server-side and stays there.

### 3.11 Desktop Rune-native ownership

#### DESK-1. Delete `PanelsState`; Rune `PaneState` should own pane geometry

**Impact:** two copies of open/width/min/max, bidirectional sync, stale reads during a drag; ~120–180 net lines. **Confidence:** proven.

`state/shell.rs` defines `PaneLayout`/`PanelsState` with `open`, `width`, `min`, `max`; `app.rs` builds `rune_kit::shell::PaneState` from the same constants. The copies are maintained bidirectionally: widget → model every poll (`lib.rs`); model → widget after prefs load and scene seeding (`app.rs`); actions mutate model then widget. `Model.panels` is read for rendering and policy (`home.rs`, `header.rs`, `app.rs`, `sidebar/ops.rs`, `timeline/ops.rs`). `PaneState` already owns clamping, drag state, peek/dock state, and rounding, so `PanelsState.min/max` duplicate its range, and `model.panels` lags the real pane until the next poll.

**Proposed shape.** `ShellWidgets.sidebar_pane`/`inspector_pane` own runtime open/width/peek/drag. `Prefs` is the only durable copy: read once at startup into `PaneState`, written from `PaneState` after a change. `Model` contains no pane geometry; any render consumer asks `s.widgets`. The frame poll may remain as a persistence flush (`PaneState` has no change callback), but it only enqueues `Prefs`; it never writes a model copy.

**Deletes/behavior.** Move pane constants beside `PaneState` construction; delete `PanelsState`; delete `panels` field/init/`apply_prefs` branches/`to_prefs` pane fields; `restore_prefs`, `*_pane_changed`, and toggles read/write `PaneState`; save `Prefs` directly; replace the bidirectional comparison with a persisted-snapshot comparison or delete it if Rune grows a change hook. Migrate consumers to `widgets.*.is_open()/width()`. Delete `Prefs.window` while here: it is always written `None` and nothing applies it. Preserve drag/peek/collapse, launch widths, overlay dismissal, one re-render per completed mutation. Deliberately changed: reads during a drag see the live widget width rather than last poll's model width; more correct. No protocol/DB migration; old prefs still parse because parsing is field-tolerant. Risk: no callback, so keep the single flush. Test width 900 → clamped 440; drag to 300 and restart → 300; toggle inspector and restart → same; `sidebar-triage` in both themes. Smallest cut: delete only `PanelsState.sidebar` and its sync, leaving inspector intact.

#### DESK-2. Make `Chord` the binding authority, not only the keycap table

**Impact:** duplicated chord literals and modifier policy; extra modifiers can fire shell shortcuts; label/action drift is invisible. **Confidence:** proven.

`state/chord.rs` explicitly states that matching stays in `main.rs`. `lib.rs` re-encodes every chord manually (`mod+k`, `mod+shift+p`, `mod+alt+n`, `mod+alt+b`, `mod+b`, `mod+[`, `mod+]`, `mod+n`, `mod+.`, `mod+1..9`, `f2`, Escape). `model_picker/mod.rs` re-encodes `mod+/`; `requests/mod.rs` re-encodes digit chords and modifier policy. `state/palette.rs` already maps commands back to `Chord`, so the table is referenced from two directions. Rune's `KeyEvent::is_command` matches a command key regardless of extra modifiers; current branches reject some combinations (`!shift`, `!alt`) but not all (`Cmd+Ctrl+K` still opens the palette; `Shift+F2` still renames). The label table cannot reveal those mismatches.

**Proposed shape.** `Chord` owns both presentation and matching: one `Keybind`/`Shortcut` row per action; context guards and precedence remain in `on_key`; no chord literal outside `chord.rs`; matching uses `matches_tx` for layout-aware behavior.

**Deletes/behavior.** Replace the manual `is_command` ladder with an ordered `match` over `Chord`, preserving existing gates: palette first, palette-open return, model picker, blocker predicate, text-selection guard for `Cmd+B`, busy/selection/Escape guards. Delete the key predicate in `model_picker::shortcut`; call it only after `Chord::ModelPicker.matches`. Encode `JumpToThread` as a digit-bearing variant or derive the digit from the matched chord. Keep `has_blocking_overlay`, `state/palette::Command::shortcut`, and palette labels. No new layer: the existing table gains `matches`; cache parsed `Keybind`s in a `LazyLock` if per-event parsing is measurable. Preserved: every current chord, priority, text-field arbitration, and busy/selection guard. Deliberately changed: extra modifiers no longer fire shell chords; matching follows the active layout. A table-driven test over each `Chord` catches label/action drift; a `--script` run can snapshot palette/model-picker/jump states. Bet: one table should drive matching, not only labels; falsified if labels are deliberately the only shared artifact and remapping is not intended.

#### DESK-3. Delete `SidebarOutline::derive` from navigation; read the rendered outline

**Impact:** double derivation on thread switches; triage can select the wrong neighbor from reply timing. **Confidence:** proven; the triage preference is a bet.

`app.rs` syncs `widgets.sidebar_outline` on every `finish_mutation`; the sidebar renders that cache; `sidebar/ops.rs` re-syncs after a filter change. But `state/sidebar_outline.rs` derives a fresh outline inside `sidebar_positions` and `nth_visible_thread`; `sidebar/ops.rs` derives one inside `next_active_after_settle`. `derive` runs the full shelf filter/sort and also builds drafts from `model.composer.draft.text`; navigation callers discard drafts or only need parent mapping for positions. A single thread switch derives twice: `show_thread` calls `switch_direction`, then `finish_mutation` derives again. `next_active_after_settle` runs in the RPC reply callback after the settle may have updated the model; depending on event/callback ordering, it can derive post-settle shelves and select the wrong neighbor.

**Proposed shape.** `ShellWidgets.sidebar_outline` is the one outline for the frame. Navigation and motion take `&SidebarOutline`; `with_draft` is the only constructor. Triage captures its next selection from the outline the user saw, before sending. No `now` parameter, since the outline does not use time.

**Deletes/behavior.** Delete `derive`; change `sidebar_positions`/`nth_visible_thread` signatures to accept the outline; move `switch_direction` to `Desktop` or pass the cache; drop the clock; drop `now` from triage/filter; capture next before `spawn_rpc`; delete unused `time::now_ms()` arguments. Preserve shelf membership/order, motion direction, jump target. Deliberately changed: triage neighbor comes from pre-action visible order rather than a race-dependent post-reply derivation. Risk: audit code that mutates the model and navigates before `finish_mutation`; those see the previous outline. Start with `nth_visible_thread(&outline, index)` plus digit jump, then `sidebar_positions`, then triage. Verify with a pure fixture whose thread order differs from a fresh derivation, plus `sidebar-triage`/`sidebar-filter` scenes. Bet: triage should select from pre-action visible order; falsified if post-settle ordering is intentional.

#### DESK-4. Move preview seeding out of production state; scenes should use the event path

**Impact:** 56 scene call sites and ~100–180 lines of preview-only production code; scenes bypass the production hydration path. **Confidence:** proven.

56 scene call sites invoke `Desktop::sync_widgets_from_model`; it copies draft, pills, focus, queries, panes, timeline rows, and sidebar outline after scenes mutate `Model` directly. `scenes/fixtures.rs` sets connection status, projects, threads, selection, open transcript, and folds directly; it never enters through `handle_session_event`, which maintains watch state, revisions, selection, and reconciliation. 19 `#[cfg(debug_assertions)]` items live in production modules (`state/cache.rs`, `state/composer_state.rs`, `state/mod.rs`, `state/shell.rs`, `app/toasts.rs`). `draft_focused` is written in release and read only by the debug sync: dead weight in release. `Prefs.window` is parsed but never applied/populated.

**Proposed shape.** Production state types contain no preview-only fields or methods. A scene constructs a `Desktop`, feeds `SessionEvent::Connected`/changes through `handle_session_event` with an inert/detached session, then sets only widget-local state (focus, hover, toast, modal submenu) through scene helpers. `finish_mutation` remains the only reconciler.

**Deletes/behavior.** Move `sync_widgets_from_model` into `scenes` or eliminate it by event hydration; delete `draft_focused` and its writes; delete debug wrappers in `state/cache.rs` (scenes use `cache_mut().workspace`); delete `CompletionState` preview methods, `Model::clear_folds`, `ContextMenu::preview`, and preview toast helpers, replacing them with scene-local constructors; delete `Prefs.window`. Preserve all release behavior; these are debug-only except the dead `draft_focused` writes. Deliberately changed: scenes that faked impossible states must construct them through production events; snapshots may expose fields that were only correct because `sync_widgets_from_model` forced them. If a transient modal has no server event, keep an explicit scene helper rather than a production field. Risk: `handle_session_event` is `pub(crate)` and accepts `None` for `Tx`, but the preview session must not dial. Start by deleting `draft_focused` and moving `sync_widgets_from_model` into `scenes`; render every scene before/after at fixed size/theme and compare hashes; then convert `seed_workspace` to a synthetic `Connected` event. Bet: scene screenshots are a product gate and must exercise production hydration; falsified if scenes are explicitly ad-hoc debugging only.

### 3.12 Crate boundaries, packaging, and build

#### BLD-1. Gate the TUI behind a `tui` feature; headless still builds it today

**Impact:** headless builds pay for ratatui/crossterm/tui-markdown/terminal-colorsaurus; `acp_smoke` builds desktop/Rune by default. **Confidence:** proven from manifests; build-time effect predicted, not measured.

`crates/viz/Cargo.toml` has only a `desktop` feature and an unconditional `viz-tui` dependency. Consequently `cargo build -p viz --no-default-features` still compiles the TUI stack, and `flake.nix`'s `headlessArgs = --no-default-features` cannot exclude it. Headless `viz` has 359 package names; `viz-server` has 312; `comm` shows 47 packages in headless `viz` beyond `viz-server`, mostly the TUI stack plus binary-only `clap`/`tracing-subscriber`. `crates/viz/tests/acp_smoke.rs` uses `env!("CARGO_BIN_EXE_viz")` without feature flags, so the smoke test builds the binary with default features, including desktop/Rune.

**Proposed shape.** `default = ["desktop", "tui"]`; `desktop = ["dep:viz-desktop"]`; `tui = ["dep:viz-tui"]`; `viz-tui` optional. Gate the `tui()` function body and `viz_tui` reference on `feature = "tui"`. One report gates `Command::Tui`/`TuiArgs` too; the other keeps the clap variant and returns a clear `"built without the tui feature"` error, so the no-argument default remains TUI and headless users use `viz server`/other subcommands. Both preserve `viz server`/`viz status` without TUI. No Nix change required for headless; keep the desktop package building desktop+TUI. Update test/CI to run `cargo test -p viz --test acp_smoke --no-default-features` (or `--features tui` if it ever needs TUI); `acp_smoke` only needs client/server.

**Behavior/risk.** Headless loses the TUI stack; `viz-server` remains 312 packages. Verify exact removal with `cargo tree`, not by claiming all 47 headless-only packages are TUI-only (`clap`/`tracing-subscriber` remain). This is a packaging win, not a warm-edit win.

#### BLD-2. Extract `viz-rpc` from `viz-client` (smallest true consumer split)

**Impact:** transcript/composer/replica edits stop rebuilding the 17.1k-line server; server no longer depends on the pure client facade. **Confidence:** proven dependency edges; no timings.

`viz-server` imports `viz-client` in only four files: `config.rs`, `environments.rs`, `server/session.rs`, `server/socket.rs`. It uses `Client`, `Endpoint`, `PeerIdentity`, `Socket`, `dial`, `Error`, and three socket timeout constants. It does not use transcript, Markdown, completion, workspace replica, or presentation copy. `viz-server/src/workspace/store/**` has 108 references to `crate::workspace` types, so store/workspace are not separable there. `viz-server/src/error.rs` mixes database/Git/harness failures with `PeerTransport`, which a server/workspace split must split first. `crates/viz-server/src/acp.rs` is an 8-line re-export, removable as duplicate wiring. MCP ownership is split: `viz-acp/src/mcp.rs` defines `McpEndpoint` containing `Arc<Endpoint>` and `Mcp`, owns `activate`, and is called from `session/drive.rs`; receipts live in `viz-acp/src/receipts.rs`.

**Proposed shape.** Move `client.rs`, `transport.rs`, `ssh.rs`, `endpoint.rs`, `error.rs`, `content.rs` into `crates/viz-rpc/src/`, plus `lib.rs` with the current transport exports (`Client`, `Connection`, `Endpoint`, `ResolveEndpointError`, `Error`, `Result`, `PeerIdentity`, `Socket`, `dial`, timeout constants, `DownloadedContent`). Move `Status` and `impl From<&Error> for Status` from `core/mod.rs`. Keep in `viz-client` initially: `core/` (except the `Client` method and `Status`), draft write/thread draft, ticket, codec/attachments, workspace replica, completion/filter/options/placement/question/links/git, `present`, `transcript`, `markdown`, `session`, `driver`, `reconnect`, facade.

**API frictions.** `core/draft.rs` has `impl crate::Client { write_draft }`; move it to a free function in `viz-client` over `Client`, update TUI/desktop callers. `content.rs::stage_prompt_attachments` needs `core::DraftAttachment`; do not make `viz-rpc` depend on `viz-client` (that reintroduces server→pure-client). Move the adapter to `viz-client` as a free function over `Client`; update four call sites. Keep `stage_blob`, content requests, and `DownloadedContent` in `viz-rpc`. Move `Status` to `viz-rpc`; desktop imports change to `viz_client::Status`. Re-export `viz_rpc` names from `viz-client` to preserve paths. Remove moved dependencies from `viz-client`; replace `viz-client` with `viz-rpc` in `viz-server` and update its four imports. No behavioral code changes.

**Effect/risk.** Transcript/markdown edits stop rebuilding the server; transport edits still rebuild rpc + client + server + UI. `viz-rpc` adds no dependency versions and removes no package from the server's closure; this is an invalidation cut, not a package-count cut. Optional client decomposition (`viz-client-core`, `viz-transcript`, `viz-markdown`, facade) is measurement-gated: desktop and TUI consume all modules, so full UI rebuilds still occur; editing transcript compiles 2.9k + facade instead of 7.9k before the same UI rebuild. Do not split `options`/`filter`/`links`/`git` further; their consumer sets are identical and the crates would be too small.

#### BLD-3. `viz-transcript` and `viz-draft-markdown` as independent leaves

**Impact:** removes the server from transcript/present and draft-Markdown invalidation; removes `pulldown-cmark` from `viz-client`. **Confidence:** proven dependency edges; size proxies only.

`viz-client/src/transcript/**` + `present.rs` = 2,885 LOC; `markdown.rs` = 1,230 LOC. `viz-transcript` would depend only on `viz-protocol`; `viz-draft-markdown` only on `pulldown-cmark`. `viz-server` uses neither. `viz-tui` uses transport, transcript, Markdown, completion, filter, and Git patch lines; it is not a leaf. `viz-protocol` unconditionally owns `schemars`, `similar`, and `pulldown-cmark` because prompt anchors and `ToolDiff` are wire data; those are not movable without smaller protocol crates.

**Proposed shape.** **`viz-transcript`:** move `present.rs` and `transcript/{mod,fold,tool}.rs`; delete them from `viz-client`; add workspace dependency and dependents in TUI/desktop; update 16 direct imports. `transcript/mod.rs` already uses `crate::present`, which keeps working because both move. No external dependency leaves `viz-client` (transcript/present only used `viz-protocol`, still needed). Editing transcript then rebuilds transcript + TUI + desktop + `viz`, not client/server. `viz-client` drops from 9,700 to 6,815 LOC; after the Markdown cut, 5,585. Source-LOC blast for a transcript edit falls from ~78,470 to ~54,545 (size proxy, not timing). This changes root `AGENTS.md`'s statement that `viz_client::present` owns canonical presentation text; update it deliberately. If preserving `viz_client::present` is mandatory, split `viz-present` (895 LOC) from `viz-transcript` (1,990 LOC) and re-export from the client, but present edits then still recheck the server.

**`viz-draft-markdown`:** move `viz-client/src/markdown.rs` verbatim; delete it and `pulldown-cmark` from `viz-client`; depend from TUI/desktop. Keep `pulldown-cmark` in desktop (timeline Markdown) and in `viz-protocol` (prompt anchors), so it remains in composite server/ACP builds. Name it `viz-draft-markdown`, not `viz-markdown`: it owns composer draft outline/edit operations, not document rendering. Land independently from `viz-transcript`.

**Effect/limits.** `viz-transcript` and `viz-draft-markdown` can depend on `viz-protocol` default features, so standalone `cargo check -p viz-transcript` does not build `rusqlite`, `gix`, or Rune. `schemars` cannot be removed from client/UI composite builds by making it optional in `viz-protocol`: feature unification enables it through the server. `pulldown-cmark` cannot be removed from server/ACP builds. More crates do not reduce cold compilation automatically; a wider DAG helps only if Cargo can schedule independent crates, and a leaf + consumer edit is usually slower than one combined crate. A wire edit still rebuilds globally.

#### BLD-4. Optional and deferred crate cuts, and when each is justified

**`viz-replica` / `viz-workspace` / `viz-completion` — phase 2.** Do not do a half-split. A `viz-completion` crate that depends on `viz-client` still pulls Tokio and transport into every completion build and does not isolate the client's state. Clean shape: `viz-replica` ← `core/**` (deps: protocol, bytes, serde, serde_json, sha2); `viz-workspace` ← `workspace.rs` (deps: protocol, replica); `viz-completion` ← `completion.rs`, `filter.rs`, `options.rs` (deps: protocol, replica, workspace, nucleo-matcher); `viz-client` keeps `session`/`core::Change`/`Ticket`/`SessionId` and depends on all three. The server can drop `viz-replica` only if transport is split from session. Benefit: completion/filter edits go from “client + server + both UIs” to “completion + both UIs,” but adds three crates and public-path churn. Justify only if those files are frequent; they are not the dominant edit classes today.

**`viz-desktop-ui` — boundary/reuse, not speed.** Potential contents: `chord.rs`, `theme/**`, `motion/**`, `ui/**`, `icons/`, `themes/`; deps Rune/rune-kit/fontique/serde/protocol. Prerequisites: make `ui/surface.rs::image_lightbox` generic over `S` (rune-kit has `Preview<S>`; no host trait), move `state/chord.rs` (it imports `rune::Shortcut`, violating the stated state boundary), change `ui/project_icon.rs` to `viz_protocol`, move icons/themes and update every `include_str!` path, update `flake.nix` `src.fileset`. Tradeoff: warm widget edits get **worse** — before, a theme/UI edit rechecks 39,206 LOC; after, ~4,000 LOC UI plus ~35,000 LOC desktop. The benefit is a compiler-enforced boundary and reuse if a second Rune consumer appears; there is only one today. Do not sell it as incremental-compilation improvement.

**`viz-tui-render` — measure first.** Modules `render`, `terminal`, `theme`, `wrap`, `markdown`, `editor`, `picker`, `osc`, `transcript` do not reference `crate::app` and can move as a group. `view.rs` cannot: every function takes `&mut App`; a `TuiHost` trait would recreate `session-view`'s `TimelineHost` problem. `ratatui` stays in the app crate anyway (`app/mod.rs` uses `ratatui::text::Line`), so this is a compilation-unit split, not a dependency cut; the render crate still needs `viz-client` for completion/filter/Git patch lines unless the optional cuts land first. Expected: app/command edits recheck ~8,400 LOC instead of 12,454; render/edit edits recheck render + app, not better. Churn shows `app/mod.rs` is hot (52 changes) and `view.rs` is not (13), so it may pay off, but measure.

**`viz-desktop-state` — defer behind completion/replica and measurement.** The strongest compiler-enforced boundary after `viz-transcript` because it makes “no Rune, no Tokio, no I/O” real. It depends on the client replica/presentation/completion, and `state` is likely hot; a state edit would rebuild state + desktop, while a widget edit would rebuild desktop only (shorter). Do not land before the completion/replica cluster and a timing measurement.

**`viz-transport` / `viz-session` — defer.** Move `client.rs`, `transport.rs`, `ssh.rs`, `endpoint.rs`, `error.rs`, `content.rs` to `viz-transport`; `session.rs`, `driver.rs`, `reconnect.rs` to `viz-session`. The server depends on transport only; UIs depend on session. This separates session edits from the server, but the server still rebuilds on transport edits, and `client.rs` is the hot file. Moderate benefit, high churn; defer until timing shows a bottleneck.

**`viz-workspace` + server split — defer, high cost.** `viz-workspace` would own `workspace.rs`, `workspace/**` (8.3k), and the ACP re-export; `viz-server` would keep `server/**`, `environments.rs`, `tasks.rs`, `tools.rs`, `daemon.rs`, `stdio.rs`, `config.rs`, `wire.rs`, `lib.rs` (~8.8k). Blockers: `error.rs` mixes workspace and peer transport; `wire.rs` aliases both sides; `Config` owns peer endpoints and workspace state; workspace still needs the ACP MCP host; migrations move with `db.rs`. Benefit: server transport/tools edits recompile ~8.8k instead of 17.1k; database edits still rebuild workspace + server almost in full. Defer unless server transport churn is measured as dominant.

**`viz-store` — reject.** 108 `crate::workspace` references, row types, decision modules, error types, and `wire.rs` cross the boundary. A store edit would still rebuild store + workspace + server. Adds API surface and migration-location complexity without isolating a consumer.

**ACP/MCP extraction — defer.** `viz-acp` is 7.8k and server is its only consumer. Full `viz-mcp` extraction requires either ACP→MCP (pulls axum/rmcp into ACP; no package win) or a host/dispatch trait because `McpEndpoint` owns the endpoint and `activate` is called from ACP session drive. Receipts cross too. ACP packages are already a subset of server's closure; there is no package cut. Optional clean cut: move `viz-acp/src/bridge.rs` and its `reqwest::Error` to server (`mcp_bridge.rs`), removing HTTP bridge code from ACP; no build-time win, clearer adapter ownership.

**Protocol, Git — reject.** Every layer depends on protocol; `rusqlite` is already optional/server-only; `pulldown-cmark` is used by server/ACP prompt anchors; schema/migrations assume one contract crate. `gix` is only in `viz-git` and server; splitting `viz-git` creates crates without keeping `gix` out of anything.

**Heavy-dependency limits.** Keep out of headless: ratatui/crossterm/tui-markdown/terminal-colorsaurus/compact_str/kasuari/line-clipping/xterm-color via `tui`. Keep out of non-desktop checks: Rune/winit/wgpu via `desktop`; already optional, but `acp_smoke` pays because it builds default `viz`. Already out: `rusqlite` (protocol feature, server only), `gix` (git/server), Rune (desktop). Cannot keep out of server: `rmcp`/`axum`/`reqwest` (ACP host/bridge), `image` (thumbnails), `pulldown-cmark` (prompt anchors), `tokio-tungstenite` (peer proxy). Nix `commonCargoSources` picks up new `.rs` files; keep migrations/themes/icons explicit; if `viz-workspace` is extracted, move `migrations/` and update the fileset. No new bins.

#### BLD-5. Rejected or de-prioritized build/deletion proposals

- **`viz-desktop-ui` without a second Rune consumer:** boundary/reuse move that likely worsens warm UI edits; deferred.
- **`viz-tui-view` split moving `view.rs`:** needs a `TuiHost` trait, recreating the `session-view` problem; do not.
- **`viz-completion` still depending on `viz-client`:** isolates files, not dependencies; fake leaf.
- **Protocol split for dependency fanout:** prompt anchors and `ToolDiff` are real wire data; rejected.
- **`viz-store` split:** rejected (108 references).
- **ACP/MCP extraction:** no package cut; deferred; optional bridge move only.
- **Full `cargo clean` timing:** evicts other agents' artifacts in a shared 296 GB target; use `cargo clean -p`.
- **A `viz-desktop-ui` split sold as a speed win:** it is not; single consumer today.
- **Rune `Menu`/native popups replacing the custom sidebar menu:** rejected. Rune has no native popup on Linux; the custom path carries submenu expansion, sections, badges, undo, row anchoring, focus/identity, and headless scene verification. The real collapse is one custom renderer whose items derive from one enum.
- **Adopting `opencode-code-view` wholesale:** rejected. It is a Rune UI application stack with its own shell/theme/pickers/state; importing it would add a second app/state model and an adapter larger than the code deleted. Take state shapes and the `rune-kit::diff` core, not the crate.
- **Server-rendered timeline rows / moving diff computation into the server first:** rejected for layering (width, folds, theme, selection, virtualization belong to presentation) and because it requires rewriting durable `ToolDiff` JSON or recomputing old rows.
- **Removing `session-view`-style host traits:** avoid; viz does not need a `TimelineHost` trait just to share transcript formatting.

#### BLD-6. Measurement protocol (no numbers were produced)

The audit's timing method, to be run in the dev shell with a disk-backed temp/target dir:

```sh
export TMPDIR=/home/vidhanio/.cache/viz-timing
mkdir -p "$TMPDIR"
export CARGO_INCREMENTAL=1
export CARGO_BUILD_JOBS=$(nproc)

# Warm one-file edit: settle, then touch and check three times.
measure_warm() { pkg=$1; file=$2;
  cargo check -p "$pkg" --locked --offline >/dev/null
  for i in 1 2 3; do touch "$file";
    /usr/bin/time -f "$pkg warm %e s" cargo check -p "$pkg" --locked --offline >/dev/null;
  done; }

# Package-scoped clean, keeping third-party deps.
measure_clean() { pkg=$1; cargo clean -p "$pkg";
  /usr/bin/time -f "$pkg clean %e s" cargo check -p "$pkg" --locked --offline; }

# Leaf plus downstream consumer.
measure_downstream() { pkg=$1; consumer=$2; cargo clean -p "$pkg";
  /usr/bin/time -f "$consumer downstream %e s" \
    cargo check -p "$consumer" --no-default-features --locked --offline; }
```

Rules: same toolchain/features/profile/target dir within a variant; separate dirs for baseline and post-change; discard the first run after a graph change and take the median of three; `cargo check` measures frontend/type-check only, not build/link cost; do not use a fresh `CARGO_TARGET_DIR` for warm comparisons; run when other agents are quiet or wrap with `flock`; `--timings` for diagnosis, not headline; `touch` changes mtime only, so verify Cargo actually rebuilt (`cargo check -v`/`--timings`) or use a disposable copy with a one-line revert. Per class: desktop `-p viz-desktop`; transcript `-p viz-client` and control `-p viz-server`; TUI `-p viz-tui`; DB `-p viz-server`; ACP `-p viz-acp -p viz-server`; wire `-p viz-server -p viz-client -p viz-tui -p viz-desktop`; Git `-p viz-git -p viz-server`; headless `-p viz --no-default-features`. Do not use `--workspace` for iteration.

---

## 4. Unresolved disagreements and product bets

These are the places where the consolidated reports point in different directions, or where the answer depends on product intent. **No choice is made here.**

### 4.1 Direct disagreements

| Topic | Position A | Position B | What would settle it |
|---|---|---|---|
| First crate cut | `viz-transcript` first: smallest independently landable cut, removes server/client invalidation (**BLD-3**) | `viz-rpc` first: the only true consumer split; transcript/Markdown become optional and measurement-gated after the server no longer depends on `viz-client` (**BLD-2**) | A measured warm-edit comparison: transcript edit vs whole-client edit, and whether the server must stop rebuilding on all pure-client edits or only presentation edits |
| Composer scope | One shared `DraftSession` + `PromptHistory` + `CompletionMachine`, ~600 lines (**CMP-3**) | Smallest draft-correctness cut first; leave prompt history and overlay precedence out of the first cut; history workflows differ by client (**CMP-2**, parent synthesis) | Whether per-thread/pill-preserving recall is required across clients, and whether TUI global recall is intentional |
| Overlay stack | Build one precedence stack now; cheapest hygiene cut (**UI-3**) | Leave out of the first cut; a generic stack could duplicate focus state Rune owns (parent synthesis) | Whether adding an overlay actually requires editing multiple lists today; Rune modal/focus behavior |
| Archive | Archive is hide-only; the second process is a bug (**RUN-1**) | ACP archive may be process-independent and write no session state; only serialization is needed | ACP/harness documentation and a process test with a warm session |
| Autonomous continuations | Full turns: unify executor, give them MCP tools and terminal fill (**RUN-2**) | Idle continuations are intentionally output-only/tool-less; delete the tool path instead | Product intent for idle continuation side effects |
| Imported history | Imported turns should look like live history; use the shared settle writer (**RUN-3**) | Import intentionally creates a distinct historical run; make that flag explicit rather than bypassing the writer | Product definition of imported-thread semantics |
| Settle | Settle is final; busy must include owed child results (**RUN-4**) | Settle is a visual shelf; task results are expected to reopen it | Whether “Settled” means all work done or only no local run |
| Native ACP subagents | Adopt: advertise capability, model child sessions, session-scope MCP grants (**DEL-4**) | Retire: delete dead vendor parent hints and keep the capability off | A real harness probe that spawns a child session and reports whether `SubagentUpdate`/`SessionMessage` arrive |
| Cancellation contract | Retry until the child is observed stopped; the local intent is not enough (**DEL-3**) | “Local intent is enough; never retry a remote stop,” but then the UI/tool must say the child may still run | Product contract for remote cancel under partition |
| `None` checkout | `None` should mean “inherit,” with explicit `Some(Local)` for current checkout (**CHK-1**) | Existing `None` meant Local for desktop/CLI; migrating drafts changes launch targets | Whether a one-time launch-target change is acceptable, or old drafts must migrate to `Some(Local)` |
| `Project.git`/`branch` | Keep as display/settings hints, not authorities for open-thread Git UI (**CHK-2**) | Delete them and make `GitStatus` the only Git representation | Whether project lists/settings need branch/Git metadata without watching every project |
| Task ledger | Keep `tasks`; it records launch intent, multiple results, origin-owned wake/delivery (**DEL-4**, rejected) | Collapse into `threads.parent`; delete the ledger/driver | Whether a child can receive several tasks and whether remote origin must serve wake/history |
| Desktop UI crate | Boundary/reuse only; no second consumer; warm edits likely worse (**BLD-4**) | Extract `viz-desktop-ui` for a compiler-enforced boundary | A second Rune consumer, or a measured warm-edit win |
| `viz-tui-render` | Measure; `view.rs` cannot move without a host trait (**BLD-4**) | Split the non-`app` modules now for a smaller UI unit | Warm app/command edit timings and churn |
| `ThreadState.live` | Keep full live tail in snapshots for reconnect/missed-delta repair (**NET-3** rejected) | Delete it; rely on `LiveDelta` | Whether deltas carry absolute versions/recovery |
| `files.read` | Keep; path/root-authorized in-app preview is not a content-plane twin (**NET-3** rejected) | Remove as duplicate transport | Whether preview can be served entirely from the content plane |
| `SavedSession.desired` | Keep durable user intent separate from observed options (**RUN-1** rejected) | Treat `options` as the saved preference | Whether a harness omits options on restore |
| `tool_update` log | Keep, but bound retention; full deletion requires a watch-contract change (**SRV rejected**) | Delete the rows/indexes/replay/orphan map; target entry is authoritative | Whether a lagging watcher must receive patches below its loaded page |
| `retain_*` | Delete only after the server returns the updated harness (**HAR-1**) | Delete now; the next full list repairs | Whether picker freshness between lists matters |
| Server-backed attachments | Keep bytes local; share only labels/refs (**CMP-2** rejected) | Store draft attachment bytes server-side | Whether drafts/attachments must follow across devices, plus a GC design |
| TUI terminal | Append-only settled scrollback + live viewport (**TERM-1**) | Keep whole-document redraw to preserve retroactive expansion/reflow | Usage data: native scrollback/copy vs resize/toggle frequency |
| Alternate-screen TUI | Reject; keep native selection/copy (**TERM-1**) | Full-window in-app scrollback would delete much of the renderer | Product choice for in-app navigation over terminal-native behavior |

### 4.2 Bets with named falsifiers

- **Large threads justify O(1)-ish streaming/fold updates.** Falsify with max entries/thread, p95 transcript length, and frame timings.
- **Desktop users want checkout review, not only TUI `/diff`.** Falsify if desktop Changes is intentionally preview-only.
- **Extracting the existing `rune-kit` diff core is acceptable license/maintenance-wise.** Falsify with a dependency/license audit and API-coupling check.
- **A merged client list can preserve Markdown coalescing across wire segment splits.** Falsify with fenced-code/table segments split across entries.
- **Users expect a thread findable in palette/resume/sidebar to be findable consistently.** Falsified by a design note that delegated children are reachable only from their parent.
- **Users expect the same command names in both clients.** Falsified if desktop's composer is intentionally harness-only beyond three builtins.
- **Native scrollback is more important than retroactive expansion.** Falsified if long scrollback/copy is more common than resize/toggle, or if the TUI is primarily a short-session client.
- **The server can atomically publish append + live + state without delaying streaming.** Falsified if live deltas cannot be held until the commit transaction closes; batch only same-transaction changes.
- **Real harnesses populate ACP message IDs.** Falsified by captures from supported harnesses; the fallback preserves current behavior.
- **Native terminal selection/copy outweighs an in-app scrollback.** Likely true for desktop, less clear for TUI.
- **The state directory is mounted and writable before the server starts.** Falsified by the unit's missing `RequiresMountsFor` and late-mount behavior.
- **Task results only append when the parent worker is idle.** Falsified by `Tasks::supervise` settling independently while the parent publishes.
- **All entry appends are serialized through the thread's worker.** Falsified by `deliver_task`.
- **A state directory has one process owner.** Not enforced; no cross-process lock, per-process leases/revision.
- **The tool-update log is bounded.** No retention/pruning exists.
- **Settle is final.** Falsified if Settle is only a visual shelf and task results are expected to reopen it.
- **Archive is hide-only.** Falsified if ACP archive is process-independent and writes no session state.
- **Autonomous continuations are full turns.** Falsified if idle continuations are intentionally output-only and tool-less.
- **Imported turns should look like live history.** Falsified if import intentionally creates a distinct historical run.
- **Clipboard/copy:** not audited.

### 4.3 Auditor-proposed sequencing (unreconciled)

The reports proposed different first cuts. These are recommendations, not decisions.

| Source | Proposed order |
|---|---|
| Architecture report (BLD-3/4) | TUI feature → `viz-transcript` → `viz-draft-markdown` → stop and measure → `viz-replica`/`viz-workspace`/`viz-completion`, `viz-desktop-ui`, or `viz-tui-render` only if measurement justifies them |
| Boundary report (BLD-1/2) | TUI gate → `viz-rpc` → optional client split measurement-gated |
| Parent synthesis in the archived thread | `viz-rpc` first; TUI optional separate; measure transcript/Markdown; then transport/server decisions |

The unresolved question is whether to remove the server's dependency on all pure-client code first (`viz-rpc`) or to remove the highest-churn presentation modules first (`viz-transcript`, `viz-draft-markdown`). A measured transcript edit with and without each cut settles it.

---

## 5. Consolidated deletion inventory

Rough source-line estimates are from the reports, overlap, and are **not additive**. “Move” items are crate extraction, not deletion; they change ownership/invalidation, not line count.

| Target | Area | Rough size | Notes |
|---|---|---:|---|
| `PanelsState` + `Prefs.window` | Desktop | 120–180 | Rune `PaneState` sole runtime owner; keep prefs flush |
| Manual chord matching | Desktop | n/a | Replace `is_command` ladder with `Chord` table + guards |
| `SidebarOutline::derive` in navigation | Desktop | n/a | Navigation reads rendered outline; triage captures before send |
| `sync_widgets_from_model` / preview fields | Desktop | 100–180 | Scenes feed production events; delete `draft_focused` |
| Shared composer session | Client/TUI/desktop | ~600 | `DraftSession`, `PromptHistory`, `CompletionMachine` |
| Thread query authority | Client/UI | ~200 | Sidebar/palette/resume/counts use one query |
| Command catalog | Client/UI | 400–450 | One `CommandId`/`CommandSpec` table; dispatch stays per UI |
| Overlay stack | Desktop/TUI | 80–120 | One precedence/dismiss path; widget state stays |
| Live + committed transcript fold | Client | 300–400 | One ordered item list; `TranscriptFold` as base |
| FileDiff model/caches | Client/desktop/TUI | 250–300 | One document; delete desktop cache and TUI recompute |
| Virtual-row version | Desktop | 120–170 | Generation only on key changes; per-row memo |
| Terminal renderer/document | TUI | ~600 + ~250 | Append-only settled scrollback; live viewport only |
| TUI submission identity | TUI/client | n/a | Reuse desktop `SubmissionKey` flow |
| Draft sync duplicate | TUI/desktop | n/a | One UI-neutral `DraftSync`; TUI preserves refs/launch fields |
| Harness retention/fallbacks | Client/desktop/TUI | n/a | Server catalog authority; delete `retain_*` and first fallbacks |
| Checkout base injection | Desktop | n/a | Remove `base: project.branch`; server resolves |
| `viz-rpc` | Build | 1.8k moved | Transport-only crate; server stops depending on `viz-client` |
| `viz-transcript` | Build | 2.9k moved | Presentation/transcript leaf |
| `viz-draft-markdown` | Build | 1.2k moved | Markdown leaf; removes `pulldown-cmark` from client |
| `viz` TUI feature | Build | small | Headless drops TUI package stack |
| `tool_update` log | Server | n/a | Not deleted outright; bounded retention proposed |
| Native subagent dead fields | ACP/protocol | n/a | Option B deletes `ToolCall.parent`/`Session` content path |
| Import direct run insert | Server | n/a | Replace with shared settle helper |
| `SavedSession` observed-option write | ACP/server | n/a | Keep `desired`; delete only observed write if overlays `desired` |
| `ThreadState` metadata | Protocol/server | n/a | Summary owns metadata; state runtime only |

---

## 6. Rejected deletions and why

The audit deliberately rejected these even though they look attractive. The reasons are part of the findings.

| Rejected | Why |
|---|---|
| Delete `Task` rows and derive subagents from child summaries | Cross-environment children are absent from the parent replica; task rows carry launch intent, idempotent keys, stop intent, delivery state, outcomes across restarts/SSH partitions. Deleting loses pending tasks, multiple results, origin-owned wake/history |
| Delete `threads.parent` and collapse the task ledger | A task can exist before its child; a child can receive several tasks/sends; the origin owns delivery/wake; `threads.parent` is also authorization/navigation, not lifecycle |
| Delete `Project.branch`/`Project.git` and make `GitStatus` the only Git representation | Project rows/sidebar/palette/settings need branch/Git metadata without watching every project; New-worktree availability must be known before selection. Keep as display/settings hints |
| Fold `ReadGitDiff` into `WatchGit` | The lazy RPC and bounded hunk types are the correct split; `WatchGit` must not carry up to `GIT_DIFF_BYTES` on every status delta or reconnect |
| Delete `ThreadState.live` | `LiveDelta` has no absolute version; the full live tail is repair after a missed delta or fresh watch |
| Remove `files.read` as a content twin | It is path/root-authorized in-app preview; the content plane is blob upload/read. Removing drops preview |
| Delete `SavedSession.desired` | `restore` needs durable user intent separate from harness-observed options; a harness that omits options would erase user model/thinking |
| Delete `retain_*` without changing the RPC | Newly probed thinking levels would disappear from the picker until the next full list |
| Delete the `tool_update` replay log outright | A live watcher's cursor cannot represent a patch below its loaded page; without the log the server must reset the page per update or add a targeted entry delta (watch-contract change) |
| Remove plan support entirely | Eliminates the `PlanRemoved` gap but discards a useful, already-rendered ACP surface; feature loss, not simplification |
| Replace the custom sidebar menu with Rune `Menu`/native popups | Rune has no native popup on Linux; the custom path carries submenu/sections/badges/undo/row anchoring/focus/headless verification; replacing pushes the same logic into platform branches |
| Adopt `opencode-code-view` wholesale | It is a Rune UI application stack with its own shell/theme/pickers/state; importing adds a second app/state model and an adapter larger than the deletion. Take state shapes and `rune-kit::diff` core |
| Server-rendered timeline rows | Width, folds, theme, selection, and virtualization belong to presentation; server rendering couples them |
| Move diff computation into the server as the first cut | Cleaner end state, but requires rewriting durable `ToolDiff` JSON or recomputing old rows and proving ACP diff fidelity |
| Alternate-screen full-window TUI | Deletes inline diff/purge/cursor/OSC 133, but breaks native selection/copy and shell scrollback; fallback only if product chooses in-app navigation |
| `viz-store` split | 108 `crate::workspace` references, row types, decisions, errors, and `wire.rs` cross the boundary; a store edit still rebuilds workspace + server |
| Protocol split | Every layer depends on it; `rusqlite` already optional/server-only; `pulldown-cmark` used by server/ACP prompt anchors; schema/migrations assume one contract crate |
| `viz-git` split | `gix` is only in git/server; more crates do not keep it out of anything |
| `viz-completion` depending on `viz-client` | Isolates files, not dependencies; still pulls Tokio/transport into every completion build |
| `viz-desktop-ui` without a second Rune consumer | Boundary/reuse move, likely worsens warm UI edits; prerequisites are nontrivial |
| `viz-tui-view` moving `view.rs` | Needs a `TuiHost` trait, recreating `session-view`'s `TimelineHost` problem |
| Full `cargo clean` timing | Evicts other agents' artifacts in a shared 296 GB target; use package-scoped clean |
| Server-backed draft attachments | Saves fire every 350 ms; uploading bytes each time is wasteful, abandoned drafts grow server state, submission already stages attachments deliberately. Evidence to reverse: attachments must follow across devices, or a server blob store with GC |
| Deleting reader pinning alone (re-landing `67bc80a`) | The revert was correct: pinning closes lazy-reader path-following but not writer creation or periodic GC against an empty DB. Use creation guard + identity check + sweep gating |
| Remove `SavedSession` observed-option write only | Keep `desired` and `options`; the duplication is the observed write inside `defer_option`, which can leave the live list stale after a turn reverts. Delete only if presentation overlays `desired` |

**Negative findings — no deletion proposed.** Some audited surfaces are already minimal and should not be “simplified”: permission admission has no duplicate (the pending row is durable state, the waiter is the one-shot transport, and the driver/DB double check is the required race guard); queue plus steer is complementary, not duplicate; the task ledger, `Project.branch`/`Project.git` hints, `ReadGitDiff`, `ThreadState.live`, `files.read`, and the custom sidebar menu all have a named consumer or protocol role. These are listed above under rejected deletions where the report gave a full argument.

---

## 7. Verification gaps and test surfaces

No runtime verification was performed. The reports repeatedly name the tests that would settle a finding; these are the main gaps:

### 7.1 Build/timing

- No wall-clock measurements of any proposed crate split or warm edit. The architecture audit's method uses package-scoped clean and `cargo check`, not full clean; see BLD-6.
- `nix develop` failed in one environment due to a full `/tmp` tmpfs. Use a disk-backed `TMPDIR`/`CARGO_TARGET_DIR`; this is not a repo constraint.
- `acp_smoke` currently builds the default `viz` binary, including desktop/Rune, unless invoked with `--no-default-features`. This affects both test cost and the TUI feature cut.

### 7.2 Process-level tests

- **Two-server peer harness is missing.** Needed for NET-1 proxy authority, DEL-2 reachability/link flaps, DEL-3 cancel under partition, DEL-1 remote child questions, and peer path of NET-2. The current `acp_smoke` covers local/reconnect only.
- **Echo fixture lacks a long-running/hold prompt.** DEL-3 needs a cancel before completion; the current `delegate` prompt completes too fast.
- **Harness probe for native subagents.** DEL-4 requires a representative harness that spawns a child session and reports `SubagentUpdate`/`SessionMessage`; the echo fixture's MCP bridge runs in the parent process and cannot prove attribution.
- **State-directory failure injection.** SRV-1 needs first-run empty, populated-without-DB, renamed/replaced dir, late mount, and second-process tests against a copy of real state.
- **Publication/cursor barrier tests.** SRV-2 needs a deterministic barrier after `Publisher::prepare`; SRV-3 needs a caller drop after commit.
- **Worktree concurrency.** CHK-3 needs two concurrent same-title creates with a barrier, plus `MoveThread`/`LaunchThread`.

### 7.3 UI/scene/terminal tests

- **Scene snapshots** for DESK-1 (pane drag/clamp/restart), DESK-2 (chord table), DESK-3 (outline differing from fresh derivation), UI-3 (overlay open/close symmetry), and the checkout default-New/current-local states.
- **Real terminal + tmux/kitty/xterm** for TERM-1: scrollback survives resize, toggle, thread switch without clear, and `$EDITOR` return; SimTerm asserts no `Clear(Purge)` after first frame and a shell marker survives.
- **ACP fixture** for TR-4 (stream > 4 KiB then commit; `State` with non-empty live) and TR-5 (two message IDs, `plan_removed`).
- **Desktop/TUI diff tests** for TR-2: modified file with `skip`, new file, two updates with identical byte/status counts but different lines; checkout hunks.
- **Composer round trips** for CMP-1/CMP-2/CMP-3: failed send restores draft/attachments; dropped response yields exactly one run; old launch after `/new` does not change target; desktop → TUI edit → desktop preserves refs and launch placement/options; offline quit replays; failed draft write remains dirty.

### 7.4 Protocol/schema/migrations

- Additive wire changes named: `ThreadState.git`, `ThreadSnapshot.summary`, `Task.attention`/`TaskStatus::Blocked`, `WaitResult` pending requests, `StopThread` active-run/stop-all, `HarnessOptionsResult` updated harness, `ThreadChange` batch, `Overlay` none (client-only). Regenerate `protocol/schema.json` with the server/schema command and update all consumers together.
- Migration `0003` for `parent_environment` is proposed with an inference risk; validate existing rows before rewriting.
- SRV-1's identity check may add a `workspace_meta` row; most other fixes expect no migration.
- Import/run-writer unification and the per-thread publication gate expect no schema change; the `entries.seq` alternative does.

---

## 8. Proven requirements the findings rely on

These were treated as established by the code/contracts; they are the assumptions behind many invariants above.

- SQLite is the workspace source of truth; blobs, materialized attachments, and scratch dirs are row-owned (`workspace/reconcile.rs`). One writer thread, separate read connections, WAL (`workspace/db.rs`). State lives at `$STATE_DIRECTORY`/XDG (`viz-config/src/paths.rs`, `workspace.rs`). Transcript watches are cursor-based by entry id (`store/transcript.rs`, `server/socket.rs`). Drafts, launches, and sends are server-owned and idempotent by request id (`workspace/drafts.rs`, `thread.rs`).
- The server owns canonical history; clients keep a disposable replica (`AGENTS.md`). A client-side merge may be lossy as a projection, but not authoritative.
- `TranscriptEntry.key` is stable from first live appearance to commit; `order` recovers start order. Tool updates revise the original entry and publish `ToolUpdate`; committed page reads exclude `tool_update` rows. Partial content and virtualization are load-bearing.
- ACP v1 supplies stable message identity (`ContentChunk.message_id`) and plan lifecycle (`SessionUpdate::PlanRemoved`); viz advertises plan support at `viz-acp/src/interaction.rs`.
- The inline TUI is intentional and documented as using terminal scrollback (`README.md`); the whole-document diff is deliberate (`cc2a380`) to support retroactive `Ctrl+O`/`Ctrl+T`, resize reflow, and unclipped streaming; tests pin these behaviors.
- `Placement.worktree == None` is defined as “workspace default” on the wire, but server `launch_defaults` resolves it from project settings.
- `Project.branch`/`Project.git` come from `fast_head_branch`, a fast path that can disagree with `Repository::discover`.
- The user asked for many small crates for compile time and enforced boundaries; compile-time gains remain unmeasured.
- `opencode-rune` is a primary reference for desktop patterns; its Rune pin differs from viz's (`6f0df42` vs `8a40d59`), so copy crate boundaries/state shapes, not APIs. `session-view`'s ~10 KB `TimelineHost` trait is a complexity to avoid; `code-view` is a useful separate view crate with prepared data and no `session-view` dependency; `opencode-ui` is a design system with multiple view consumers; `rune-kit` gates syntax/markdown/mermaid/math behind features.

---

## 9. Source reports and coverage

Thirteen task results were consolidated, plus the parent thread's synthesis messages. Coverage by focus:

1. **Architecture/crate graph and `opencode-rune` patterns:** package graph, LOC, heavy deps, invalidation classes, `viz-transcript`/`viz-draft-markdown`/`viz-desktop-ui`/`viz-tui-render`/`viz-transport` options, Rune patterns, timing method.
2. **Crate boundaries (server/headless):** `viz-rpc`, TUI feature, optional client split, workspace/store/ACP/protocol/Git decisions, package counts, verification commands.
3. **Composer:** draft data/history/completion ownership, thread query authority, command catalog, overlay stack, server-backed attachment rejection.
4. **TUI persistence/composer:** submission identity, draft sync/round-trip, interrupt scope, harness catalog retention.
5. **Timeline/transcript:** live/committed fold, FileDiff model/caches, virtual-row version, rejected `opencode-code-view`/server-diff approaches.
6. **TUI terminal/scrollback and live updates:** inline renderer authority, `State`/`Live` split, ACP message identity/plan removal, append-only tradeoff.
7. **Rune-native desktop:** `PanelsState`, `Chord`, `SidebarOutline`, scene preview seeding, rejected native menu.
8. **Server lifecycle:** state machine, archive second process, continuation executor, import settlement, triage busy predicate, rejected `SavedSession` deletion.
9. **Rust/storage:** state-dir creation authority/GC, entry id/cursor race, post-commit publication, rejected full `tool_update` deletion, attachment lease/launch-draft edges.
10. **Cross-stack:** child question as timeout, TUI draft/launch-state loss, three harness resolvers, rejected task-row deletion.
11. **Delegation:** reachability vs durable status, cancellation retries/peer timeout, native subagent identity/capability, rejected `threads.parent` collapse.
12. **Transport:** proxy principal/scope bug, `hello` handshake, `ThreadSummary`/`ThreadState` duplication, rejected live-tail/files-read deletion.
13. **Checkout/Git/worktrees:** Local/intent resolution, Git as checkout property/liveness, concurrent worktree creation, rejected `Project.branch`/`Project.git` deletion and `WatchGit`/`ReadGitDiff` fold.

The consolidation preserves each report's proposed deletions and falsifiers. Where a report used a different name for the same concept (e.g. draft “refs,” “pills,” “mentions,” “annotations”), this document uses the wire term `Prompt`/`PromptRef` and notes the UI term only where behavior differs.
