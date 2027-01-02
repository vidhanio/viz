# viz — Architecture & Rebuild Plan

**Build the complete headless product first.** A person or agent can run viz, delegate work across local and remote machines, leave it working, reconnect from any client, and recover cleanly after disconnects or restarts. Only after the headless server, client library, and CLI pass acceptance across the full feature set do we start the TUI, followed by Desktop.

**Current status** — Phase 0, Phase 1 (1a–1d), Foundation Polish (**F1** relational `STRICT` SQLite, **F2** domain newtypes + `cli.Value` + `VIZ_THREAD`), **all Phase 2 rows (2a–2k)**, **S1–S20** simplification, zero-caps, readiness-polling, Waker event loop, mirror collapse, Lead/Bot unification, generic connector hub (`ConnectorKind` + `ConnectorHub` + typed `viz discord send|read|react`), total refined `@sealed` types (`where` + derived `bind.Pack`/`std.Json`), dual unbiased Astra cold-read correctness hardening passes (S19: SQLite `i64::MAX` boundaries & worker usage fault isolation, stop→send race invariant, idle cancel overlap deferral, model-switch task retirement, durable steering history, private stderr wakeup isolation, transient TZ EIO backoff, shell-quoted runnable answer commands, typed `FormValue` form answers, orphan-safe two-phase blob GC, O(turns+threads) dispatch; S20: non-destructive worktree rollback without `--force`, A→B→A incremental session continuity watermark `sessions.last_turn`, slash-command-safe instruction/handoff preservation `sessions.instructions_delivered` + `is_literal_slash_command`, per-occurrence attachment `filename`/`mime` preservation, distinct `(kind, id)` `TaskSelector` + monotonic task cancellation `State.resolve_task_cancel` + `verify.Model`, truthful steering admission vs confirmed `Delta.SteeringResolved` + zero-copy `follow_sent`, `ListenerPollState` backoff re-arming on failed `Poll.register_fd`, unified `WorkerCompat`, `Option<SessionId>` in `pkg/acp`, and `Conversation.cwd: Option<str>`), test-suite diet + `SimDisk` SQLite crash-cut sweeps + `verify.simulate_with`, and structural-guard passes (zero `allow_ffi: true` grants in `workspace.blood`; SQLite v8 `viz_relational_v8` with normalized `connector_bindings`, session watermarks, per-occurrence attachment metadata + no FTS5 + `AUTOINCREMENT` `entries.cursor` + lazy receipt/turn-attachment hydration; Wire v25 `@derive(bind.Pack)` with no `.Capacity`/`.Limit`/`Response.Busy`, no `LIVE_TURNS`/`PAGE_SIZE`/`LIVE_PREVIEW_BYTES`, slim BLAKE3 `CommandHash` `Reply`, unbounded `Delta.TurnChunk` + `Delta.ThreadUpsert` + `Delta.SteeringResolved`, `TaskSelector`, `std.VecDeque` delta ring, decoupled `Page`, long-poll `Request.Next { wait_ms }`, unified `Scope`, `linear enum PeerTransport`, `Event.ControlFailed`, and unified `FrameDecoder`/`serve_stdio`; cut `viz git`, standalone `viz worktree`, and CLI slash interpreter leaving lean `viz run --worktree [--branch]`; real `std.sys.Waker` Discord wakeup + readiness-driven `std.sys.Poll` + unified `evict_worker` + `log.File` sink; evicted SDK test doubles so `pkg/acp` & `pkg/discord` ship pure prod batches; slim Tier 3 structural `tools/guard.blood` enforcing `@sealed` on `str`/`*Str` newtypes with informational LOC readout), and **Phase 3a–3b** (end-to-end cross-feature multi-server & paused-bot/timer/Discord recovery acceptance tests in `tools/lab/host_acceptance_tests.blood`, clean checkout isolation, zero-lint `just gate`, `just test-scrub`, and reproducible `nix build .#default && nix flake check`) are complete.
Paused cleanly at **Phase 3c · Owner Walkthrough** right before **Phase 4 TUI MVP** begins.

See [AGENTS.md](AGENTS.md) for coding standards and [plan-evidence.md](plan-evidence.md) for benchmarks and prior investigations.

---

## 1. Core Architecture & Product Model

Everything in viz builds on five orthogonal primitives:

1. **Machine (`Machine` + stable `StoreId`)** — One authoritative daemon owning one SQLite DB, one working filesystem, its local Git repos, blobs, and agent child processes. Clients key everything by composite `(Machine, LocalId)` (inspired by T3 Code) so local and remote work share one model with no second execution path for SSH.
2. **Project (`Option<Project>`)** — Optional directory/repository root with a name, absolute working path, and one permanent **Lead** identity (enforced by a `CHECK` constraint and unique partial index in SQLite). Fresh servers start with zero projects; `viz run`, `viz thread create`, and `viz bot create` create clean projectless threads/bots (`project: .None`) unless `--project` is supplied.
3. **Thread (`Thread`)** — Sequential per-machine positive integer (`1, 2, 292`) for effortless CLI/human use, never reused after deletion, typed as a `Thread` newtype. Supports optional `project: Option<Project>`, `kind IN ('thread', 'lead', 'bot')`, optional `parent: Option<Thread>`, optional directory override (`Option<AbsPath>`), and per-harness `sessions(thread_id, harness)` so switching harnesses and back preserves session IDs and settings.
4. **Turn + Queue (Server-Owned Execution)** — At most one active turn per thread (enforced by SQLite partial unique index), an ordered durable `queue` handling both **steer** and **queue** intents solely on the server, and structured **Entries** (prompt, assistant text, tools, usage, notices, questions, status). Streaming uses single-write persistence: `entries.body` is authoritative (`turns.output` is dropped).
5. **Subscriptions & Wakeups (Agent-Native Orchestration)** — Durable server-owned parent/watch subscriptions. Delegated children (`viz run --detach`, automatically parented via `VIZ_THREAD`) wake their parent **once** on actionable transitions (`completed`, `failed`, `cancelled`, `interrupted`, `question`), coalescing concurrent completions and respecting `paused`.

### Invariants

- **Keep installed paths:** Honor `VIZ_STATE` and `VIZ_CONFIG` with XDG defaults (`~/.local/state/viz`, `~/.config/viz/config.toml`), `viz.sock`, and `viz.service` (`Type=notify` + watchdog; no `LISTEN_FDS` socket activation or `viz.socket`). Never reset existing data automatically or touch user state during development.
- **One Sans-I/O path through production and simulation:**
  1. Client assigns one `Operation` ID per intent (retried with the same ID; fresh identical prompt gets a new ID). Disconnect never cancels work.
  2. Pure synchronous `State.decide` / `State.plan_*` validates against a versioned read with zero `State.clone()` and zero I/O.
  3. Runtime persists state, receipt, revision, and pending work atomically in one SQLite transaction on a single persistent `sql.sqlite.Open` layer (locked via `StoreLock` before opening SQLite or binding the socket; teardown in reverse), then commits the version-checked plan in place.
  4. External drivers (ACP, Git worktrees, timers, Discord, SSH) run **outside** pure decisions and DB transactions, reporting completions tagged by `(Machine, Target, Operation)`.
  5. Subscribers apply ordered revisioned updates after a snapshot and automatically fall back to a replacement snapshot on lag or gap; at equal revisions two clients agree on all server facts.
- **Strict relational SQLite v8 (`viz_relational_v8`, Wire v25):**
  - Managed via `sql.migrate(...)` in `STRICT` mode with `CHECK` constraints (`head.singleton = 1`, nullable `timers` kind constraints, NULL-safe `receipts` allocated/disposition constraints), real foreign keys, partial unique indexes (`threads_one_lead`, `turns_one_running`, normalized `connector_bindings` `(kind, profile)` uniqueness), monotonic `INTEGER PRIMARY KEY AUTOINCREMENT` `entries.cursor`, and plain case-insensitive SQLite substring search (`instr(lower(e.body), lower($term)) > 0`, no FTS5 table).
  - Lazy startup hydration: hydrates `turn_attachments` only for live turns, hydrates only `pending` questions, and looks up historical `receipts` on demand in SQLite rather than loading unbounded history into RAM.
  - Normalized tables: `head`, `projects`, `threads`, `connector_bindings`, `turns` (no `output` column; `entries.body` is authoritative), `queue`, `questions`, `question_choices`, `question_answer_fields`, `timers`, `timer_firings`, `watches`, `watch_targets`, `wakeup_deliveries`, `pending_wakeups`, `sessions`, `thread_usage`, `receipts`, `receipt_items`, `blobs`, owner-specific attachment FK tables (`entry_attachments`, `turn_attachments`, `queue_attachments`, `receipt_item_attachments`), and `entries`.
  - JSON in SQLite is reserved strictly for genuinely open-ended extension payloads (e.g. arbitrary ACP tool metadata), never for projects, threads, edits, or session bindings.
- **Readiness-driven runtime, zero invented caps, zero FFI:**
  - `workspace.blood` declares zero `allow_ffi: true` grants; `std.sys.Poll` readiness loop + real `std.sys.Waker` Discord wakeup + unified `evict_worker` + long-poll `Request.Next { wait_ms }` + `log.File` sink run with zero sleep polling in production runtime/CLI.
  - Deleted cap error affordances (no `.Capacity`, no `.Limit` on core/wire, no `Response.Busy`, no `LIVE_TURNS`/`PAGE_SIZE`/`LIVE_PREVIEW_BYTES`) backed by anti-cap behavioral tests, lean Tier 3 structural `tools/guard.blood` (pure-core `caps: []` + zero FFI, `Host`/`.Live` wiring restricted to `src/cli/main.blood`, no `.py`/`.pl` scripts, no conflict markers, plus informational LOC readout), and phase-boundary cold reads.
  - Core, runtime, CLI, and `pkg/*` `package.blood` manifests split tests into `[.Test, .Leaf]` batches, and library/runtime/lab packages use the official Blood `verify` package.
- **Parse, don't validate:** Distinct `Copy, Eq, Hash` domain newtypes (`Machine`, `StoreId`, `Project`, `Thread`, `SessionId`, `Operation`, `Revision`, `EntryPos`, `Cursor`, `Timestamp`, `PeerId`), total Blood 0.0.30 refined `where` aliases (`LabelStr`, `PositiveU64`, `DiscordReadLimitU64`, `ConnectorProfileStr`, `ExternalUserIdStr`, `ReactionEmojiStr`, `UploadFilenameStr`, `BlobDigestStr`, `MachineNameStr`) with `impl std.Show` backing `@sealed @derive(..., bind.Pack, std.Json) @std.Json(transparent)` wrappers (`HarnessName`, `PresetName`, `ModelName`, `EffortLevel`, `TaskId`, `ScheduleName`, `DiscordChannelId`, `DiscordMessageId`, `DiscordUserId`, `DiscordReadLimit`, `ConnectorProfile`, `ExternalUserId`, `ReactionEmoji`, `UploadFilename`, `BlobDigest`, `MachineName`), plus `SafeRelPath`, `SshHost`, `SshUser`, `SshPort`, `RepoRoot`, `BranchName`, `CommitOid`, `SecretRef`, `discord.BotToken`, `Option<T>` over sentinels, exhaustive enums, and `cli.Value` parsers at the CLI edge.
- **Crash-durable content-addressed blobs:** `BlobStore` writes through Blood 0.0.30's `std.sys.AtomicFile` (`0600`, `commit_durable(.Ordered)`) with parent/shard `sync_dir_os`, reads through `std.sys.Fs.read_regular_bounded_nofollow`, sweeps leftover `.*.tmp.*` / `.*.blood-tmp-*` temp files under verified non-symlink shard directories during GC, and is verified across every disk-crash cut point with `std.sim.sim_fs_cut_sweep()` + `std.sim.SimDisk()`.

---

## 2. Package Boundaries & Standalone SDKs

Enforced by Blood manifests and `blood check --frozen` (zero `allow_ffi: true` grants in `workspace.blood`):

| Path & Package | Allowed App Deps | Caps | Owns |
| --- | --- | --- | --- |
| `src/core` (`viz.core`) | None | `[]` | Pure domain model (`viz.core`), server decisions/plans (`viz.core.server`), and client projection/federation (`viz.core.client`) |
| `src/runtime` (`viz.runtime`) | `viz.core`, `acp`, `discord` | Host subset | Wire protocol v25 (`@derive(bind.Pack)`, `FrameDecoder`, `serve_stdio`, `linear enum PeerTransport`, `PeerLink`, long-poll `Next`), `std.sys.Poll` + `WakerSlot` serve loop, unified `evict_worker`, `toml` config (`src/runtime/config.blood`), persistent SQLite v8 (`sql.Db`), `StoreLock`, ACP workers, lean `worktree.blood`, blobs (`AtomicFile`), timers, `ConnectorHub` + Discord (`tls.Unaudited`), `log.File` sink, `systemd` `Type=notify` + watchdog |
| `src/cli` (`viz`, root `.`) | `viz.core`, `viz.runtime` | Host | Root composition (`VIZ_STATE`, `VIZ_CONFIG`, `VIZ_THREAD`), unified `@derive(cli.Command)` tree, `cli.Value` parsers, formatting, exit codes |
| `pkg/acp` (`acp`) | None | `[]` | Pure standalone ACP v1/v2 client protocol, streaming updates, permissions/forms/URLs, opt-in steering (zero test doubles in prod batch) |
| `pkg/discord` (`discord`) | None | `[]` | Pure standalone Discord v10 gateway & REST client, rate-limit buckets, typed models (zero test doubles in prod batch) |
| `tools/lab` (`lab`) | `viz.core`, `viz.runtime`, `acp`, `discord` | Test/Host | Model/E2E/process acceptance tests, evicted SDK test doubles (`script.blood`, `discord_double.blood`), and scripted agent |

### Standalone Libraries under `pkg/`

Reusable outside viz (no `viz.*` or `src/` deps even in tests; pure core with injected effects; exhaustive types, secret redaction, and formal `verify` specs; test doubles live in `tools/lab/` so SDK prod batches stay 100% production code):

- **`pkg/acp` (`acp`, `caps: []`)** — ACP v1 and v2 client protocol, capability negotiation, session lifecycle/resume/load, typed streaming updates, permissions/forms/URLs, opt-in extensions (steering).
- **`pkg/discord` (`discord`, `caps: []`)** — Discord v10 gateway heartbeat/resume/reconnect, REST sends/replies/reactions/history/files/typing, `ratelimit` buckets, typed models.

---

## 3. Agent-Native CLI Design

Generated from one `@derive(cli.Command)` definition (`cli.parse`, `cli.help`, `cli.render_error`, `cli.complete`):

- **Conventions:** Primary target/prompt positional; all modifiers/scopes/pagination as `--flags`; universal `--json`; stdout strictly data, stderr strictly diagnostics; **server-assigned IDs only (no `--id` flag)**; literal prompt text with no CLI slash-command interpreter; exit codes `0` ok, `1` failure, `2` usage/unavailable, `3` refused/question, `4` connection lost, `5` cancelled, `6` interrupted, `78` config error, `124` timeout.
- **`VIZ_THREAD` caller identity:** Automatically injected into every ACP worker env, parsed once at `src/cli/main.blood` into `Option<Thread>`:
  - `viz run` / `viz thread create`: auto-defaults `--parent` to `VIZ_THREAD` and inherits its project (override with `--parent`, `--project`, or `--root`).
  - Read-only `viz show` / `viz thread show`: defaults `THREAD` to `VIZ_THREAD` when omitted.
  - Mutating/destructive commands (`send`, `stop`, `delete`, `archive`, `move`, `rename`): always require explicit `THREAD`.
  - Reactive watches (`viz watch`): automatically default `--from` to `VIZ_THREAD` when omitted.
- **Actual shipped commands:** `server run|stdio|logs|validate|connectors`, `run` (with `--worktree [--branch]`), `send`, `discord send|read|react`, `stop`, `show`, `search`, `list`, `project`, `thread`, `models`, `usage`, `queue` (`list|edit|take|promote`), `questions`, `answer`, `tasks`, `blob` (`get|gc`), `timer` (`add|set|list|cancel`), `bot` (`create|set|pause|resume|wipe`), `watch`, `wait`, `message`, `machines`, `completions`. *(Cut: `viz git`, standalone `viz worktree`, `viz harnesses`, and CLI slash interpreter.)*

---

## 4. Execution Roadmap

### Completed
- [x] **Phase 0 (0a–0b):** Clean headless build root, package boundaries, `viz` naming.
- [x] **Phase 1 (1a–1d):** Core retry/dedup story, deterministic Lab loop & replay, durable Unix socket + SQLite store, standalone `pkg/acp` over real pipes.
- [x] **Phase 2a:** Projects, lead identities, threads, hierarchy, archive/restore, safe preview-confirmed deletion, transcript paging & search.
- [x] **Stdlib, Architecture & Simplification Passes (F1, F2, S1–S20):**
  - Zero `allow_ffi: true` grants in `workspace.blood`; direct relational `STRICT` SQLite v8 (`viz_relational_v8`) with owner-specific attachment FK tables preserving per-occurrence `filename`/`mime`, session continuity watermarks (`last_turn`, `instructions_delivered`), single-write streaming (`entries.body` authoritative), `AUTOINCREMENT` `entries.cursor`, NULL-safe receipt CHECKs, nullable timer columns, lazy receipt & turn-attachment hydration, and plain SQLite substring search (no FTS5).
  - Unified `toml` config loader in `src/runtime/config.blood`, collapsed CLI/SQLite/client/federation mirrors and DTOs, `@derive(bind.Pack)` Wire v25 (no `.Capacity`/`.Limit`/`Response.Busy`, no `LIVE_TURNS`/`PAGE_SIZE`/`LIVE_PREVIEW_BYTES`, slim BLAKE3 `CommandHash` `Reply`, `Delta.ThreadUpsert`, `Delta.SteeringResolved`, `TaskSelector`, unbounded `Delta.TurnChunk` with byte `offset`, `std.VecDeque` delta ring, decoupled `Page`, long-poll `Request.Next { wait_ms }`, unified `Scope`, `linear enum PeerTransport`, unified `FrameDecoder` + `serve_stdio`).
  - Real `std.sys.Waker` Discord wakeup + readiness-driven `std.sys.Poll` serve loop with `ListenerPollState` backoff recovery, unified `evict_worker` cleanup funnel + `WorkerCompat`, persistent `sql.sqlite.Open` layer + reverse `StoreLock` teardown, `log.File` sink, and evicted SDK test doubles (`pkg/acp` & `pkg/discord` pure prod batches).
  - Cut `viz git`, standalone `viz worktree`, and CLI slash interpreter in favor of lean non-destructive `viz run --worktree [--branch]`; cut ~3,400+ net LOC of mock-only, echo, duplicate, and fake-mutant test bloat while preserving all real `verify.Model`/`Spec.explore`/`Spec.conform`/`Spec.liveness`/`ReachTracker`/`verify.property` proofs, `SimFs`/`SimDisk` crash-durability tests, replayable shrunk ASCII-opcode simulator (`tools/lab/sim_tests.blood`), and real E2E tests; slim Tier 3 structural `tools/guard.blood` with informational LOC readout (`prod: 29,735 LOC`, `tests: 24,362 LOC`, 241 pure/host + 25 process E2E tests).
- [x] **Phase 2b:** Dual-version ACP v1/v2 auto-negotiation & dynamic `configOptions`, multi-harness config/presets, `ProbeGen`-fenced discovery, mid-turn model/effort selection, warm-session LRU/TTI (`WarmPool`), structured context handoff & `SessionLost` recovery, exact `pkg/decimal` tree cost totals, and `viz models`/`usage`/`thread set`. *(Subscription quota drivers are deferred post-TUI.)*
- [x] **Phase 2c:** Server-owned lean 3-state steering & queueing (`Waiting`/`Steering`/`Halted`, `--queue`, `viz queue list|edit|take|promote`, `viz stop --tree` returning grouped halted items, `TakeBack` returning popped items + attachment slots directly), durable `STRICT` SQLite `questions` + `question_choices` + `question_answer_fields`, live ACP deferred permissions/forms/URL questions (`viz questions`, `viz answer`, exit `3` on pending question) with client `AnswerTracker`, and background tools/terminals/notices/commands with session provenance & independent cancellation (`viz tasks --cancel`).
- [x] **Phase 2d:** Content-addressed blob store (`BlobDigest`, `BlobRef`, `AttachmentSlot`, `BlobError`), `AtomicFile` + `read_regular_bounded_nofollow` durability, temp-file GC sweep, wire `PutBlob`/`GetBlob`/`CleanupBlobs`, durable `STRICT` SQLite (`blobs` + owner-specific attachment FK tables), ordered mixed attachments + ACP image block delivery with complete `[Attachment notices]` headers, and `--attach` on `viz run`/`viz send` plus `viz blob get|gc`.
- [x] **Phase 2e:** Lean linked worktree lifecycle (`src/runtime/worktree.blood` with disabled repo hooks, sanitized `GIT_*` env, exact branch validation, timeout/rollback cleanup) driving `viz run --worktree [--branch]`, verified by isolated temp-repo `@tag("host")` & `@tag("process")` tests. *(Cut: `viz git` and standalone `viz worktree` CLI wrappers; agents run `git` directly.)*
- [x] **Phase 2f:** One-shot reminders and named repeating 5-field cron schedules (`TimerId`, `ScheduleName`, `TimerKind`, `TimerInfo`, `Scope`) wired end-to-end across contract, Wire v25, pure server, `STRICT` SQLite (`timers` + `timer_firings` `OccurrenceKey` deduplication), TZif-backed runtime tick loop (`serve.blood`), pure client, and `viz timer add|set|list|cancel` CLI.
- [x] **Phase 2g:** Project leads (`threads_one_lead` protection), persistent bots (`CreateBot`, `SetInstructions`), restart-durable `Pause`/`Resume` (suppressing automatic timers and wakeups), `Wipe` (`wipe_gen` + `context_since` boundary with warm ACP session eviction while substring search preserves pre-wipe history), attributed inter-thread `RelayMessage`, durable coalesced `WakeupKey`-deduplicated reactive parent & `--all`/`--any` watch subscriptions (`watches`, `watch_targets`, `pending_wakeups`, `wakeup_deliveries`), and `viz bot|watch|wait|message` CLI.
- [x] **Phase 2h:** Autonomous CLI Discord v10 connector wired end-to-end over standalone `pkg/discord` (`caps: []`, fixed-window rate-limit buckets in `std.SecureMap`, `verify` proofs) and Blood's `http` + `tls.Unaudited` behind `service DiscordTransport` (`LiveDiscordTransport` with `WakerSlot` wakeup in production, `DrtLocalTransport` in tests), generic `ConnectorKind` + `ConnectorHub` with 1:1 unique Lead/Bot↔`ConnectorRef` binding in normalized `connector_bindings`, Wire v25 `Connectors`/`Connector(ConnectorRequest.Discord(DiscordAction))` RPCs, `Event.ControlFailed`, `DiscordDriver` startup-loaded profiles/secrets + authorized inbound wakeups (neutralized quotes, pause-aware, zero automatic turn forwarding), and typed CLI commands (`viz discord send|read|react`) + `viz bot create/set --connector/--no-connector` + `viz server connectors`. *(Production audited TLS backend awaits deployment hardening.)*
- [x] **Phase 2i:** Multi-machine SSH federation wired end-to-end over `viz server stdio`, configurable `machine_id` with collision validation in `config.toml`, unified linear `PeerLink` (`Unix` | `Ssh`) with bounded timeouts and clean `defer` process teardown, global `--machine <name>` routing (with `VIZ_THREAD` remote collision safety and exit-2/exit-4 no-fallback diagnostics), `viz machines [--json]`, federated `--all-machines` on `viz list`/`viz search`/`viz project list` backed by `viz.core.client.FederatedClient`, and isolated real-process two-server SSH partition/reconnect tests (`tools/lab/host_stdio_tests.blood`).
- [x] **Phase 2j (cut):** Cross-machine thread moving was removed in favor of SSH federation (`--machine`, `--all-machines`); `viz thread move <THREAD> --dir <PATH> | --inherit` remains for local working-directory overrides.
- [x] **Phase 2k:** Startup-only validated configuration loading (`LoadedConfig` + `ServerOps`, fail-fast on invalid config) and offline `viz server validate`, structured offline-readable per-thread/server JSONL diagnostic logs (`ThreadLogStore` via `log.File` + `std.Log`, omitting prompts/answers/secrets by construction), lean `src/runtime/systemd.blood` `Type=notify` readiness and watchdog integration (no `LISTEN_FDS` socket activation or `viz.socket`), graceful shutdown, offline `viz server logs`, `--help`, `completions`, Nix/Home Manager support, and isolated real-process operational tests (`tools/lab/host_ops_tests.blood`).

### Deferred / Post-TUI Items
- Subscription quota/pace drivers (not shipped in current headless build).
- Turn-snapshot diff APIs (not shipped; agents use `git` directly in headless mode).
- `journald` native log sink integration (current logs are structured per-thread/server JSONL files read offline via `viz server logs`).
- `LISTEN_FDS` socket activation / `viz.socket` (current `systemd.blood` implements `Type=notify` + watchdog only).
- Audited TLS backend (`tls.awslc`) replacing `tls.Unaudited` in production Discord transport.

---

## 5. Phase 3 · Headless Acceptance & Testing Contract

**No TUI or desktop code before Phase 3 passes.**

- **Testing ladder:**
  1. `verify.Model` + `verify.Spec.explore`/`conform`/`liveness` + `verify.ReachTracker` + `verify.property` for stateful/protocol invariants (`viz.core` server admission/queue/questions/wakeups/federation, `viz.runtime` `ConfigSyncState`, `pkg/acp` v1/v2 `Client`, `pkg/discord` gateway/buckets/`split_message`), plus the replayable delta-shrinking ASCII-opcode simulator (`tools/lab/sim_tests.blood`) and `just test-scrub` (`BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 BLOOD_NO_VERDICT_CACHE=1`).
  2. Simulation & crash-durability tests (`std.sim.sim_fs_cut_sweep()` + `std.sim.SimDisk()`, `sql.sqlite.Memory`, `std.sys.{MemFs,Clock.Fixed,Random.Fixed}`).
  3. Real isolated boundaries (`sql.sqlite.Open`, real Unix sockets, ACP v1/v2 subprocess pipes, real temporary Git repos, isolated SSH) in `tools/lab/host_*_tests.blood` (`@tag("process")`).
- **Deliverables:**
  - [x] **3a · Cross-feature recovery (`tools/lab/host_acceptance_tests.blood`):** Project lead delegates local worktree & remote SSH children with deleted-source binary attachments; disconnect, live deferred questions, independent second clients answer with lost ack + idempotent retry, complete, wake lead once + watched remote completion; restart both servers and verify blobs, receipts, worktrees, federated search, and zero post-restart wakeups. Second scenario (`@tag("host")`) with persistent `sql.sqlite.Open`, one-shot + repeating timers, paused bot, `std.r#test.wait_until`, and `DrtLocalTransport` across restarts.
  - [x] **3b · Isolation, test diet, verification & speed:** S1–S20 complete, clean isolated temp paths across all suites, zero-lint/zero-violation `just gate` (`check`, `lint`, `guard`, `test all`, `test-cli`, `fmt-check`), `just test-scrub`, reproducible `nix build .#default && nix flake check`, and lean high-signal test suite (`prod: 29,735 LOC`, `tests: 24,362 LOC`, 241 pure/host + 25 process tests).
  - [ ] **3c · Owner walkthrough:** Live CLI exercise, capability report, review steering/queue defaults and initial TUI scope — paused cleanly here right before Phase 4 TUI MVP begins.

---

## 6. Phases 4–6 · TUI MVP, Desktop MVP & Backlog

- **Phase 4 · TUI MVP (`src/tui`, using `tui`/`terminal`/`md`/`syntax`):** Fresh package consuming `viz.core` (`viz.core.client`) and `viz.runtime` (`viz.runtime.wire`). Local single-project MVP: start thread, edit/paste/send, stream, steer/queue, stop, switch threads, disconnect/recover. Review rows **T0–T4** one at a time with explicit owner sign-off.
- **Phase 5 · Desktop MVP (`src/desktop`, using `ui`/`ui.app`/`ui.desktop`/`ui.tokens`/`motion`):** Starts only after T4 acceptance. Native desktop presentation over the same client library and behavior; review rows **D0–D4** individually.
- **Phase 6 · Backlog (owner-chosen, TUI first then Desktop):** (1) Questions & forms, (2) Queue editing / tree cancel / attachments / tools, (3) Search / projects / remotes / models, (4) Git review / diff quoting / markdown / images / terminal panes, (5) Leads / bots / connectors / schedules / deferred quota drivers & turn-snapshot diffs.

---

## 7. Installation (Separate Owner-Directed Event)

Completing milestones never installs viz or resets user state. At install time: back up existing state, stop active services, initialize a fresh store in the configured XDG paths, refuse unexpected database formats with an actionable error (never wipe automatically), and verify activation, restart, and reconnect.
