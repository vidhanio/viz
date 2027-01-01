# viz — Architecture & Rebuild Plan

**Build the complete headless product first.** A person or agent can run viz, delegate work across local and remote machines, leave it working, reconnect from any client, and recover cleanly after disconnects or restarts. Only after the headless server, client library, and CLI pass acceptance across the full feature set do we start the TUI, followed by Desktop.

**Current status** — Phase 0, Phase 1 (1a–1d), Foundation Polish (**F1** relational `STRICT` SQLite v5, **F2** domain newtypes + `cli.Value` + `VIZ_THREAD`), **all Phase 2 rows (2a–2k)**, **S1–S8** simplification, zero-caps, readiness-polling, and verification hardening passes (SQLite v5 `viz_relational_v5` without FTS5 + `AUTOINCREMENT` `entries.cursor` + lazy receipt/turn-attachment hydration, Wire v19 `@derive(bind.Pack)` + slim BLAKE3 `CommandHash` `Reply` + unbounded `Delta.TurnChunk` + `Delta.ThreadUpsert` + `std.VecDeque` delta ring + decoupled `Page` + long-poll `Request.Next { wait_ms }` + unified `Scope` + `linear enum PeerTransport` + unified `FrameDecoder`/`serve_stdio`, `std.sys.Poll` + `ignore_sigpipe()` with zero sleep loops in production runtime/CLI, zero invented caps reduced from 40 to 7 external API/OS/ring constants mechanically enforced by `tools/guard.blood` in `just gate`, `[.Test, .Leaf]` batches across core, runtime, CLI, and `pkg/*` manifests, official Blood `verify` package with no vendored `vendor/verify`, real `verify.Model`/`Spec.conform`/`ReachTracker`/`verify.breaks` proofs across core/ACP/Discord, replayable shrunk ASCII-opcode simulator in `tools/lab/sim_tests.blood`, and `just test-scrub`), and **Phase 3a–3b** (end-to-end cross-feature multi-server & paused-bot/timer/Discord recovery acceptance tests in `tools/lab/host_acceptance_tests.blood`, clean checkout isolation, zero-lint `just gate`, and reproducible `nix build .#default`) are complete.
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
  3. Runtime persists state, receipt, revision, and pending work atomically in one SQLite transaction on a single persistent `sql.sqlite.Open` layer (locked via `StoreLock` before opening SQLite or binding the socket), then commits the version-checked plan in place.
  4. External drivers (ACP, Git, timers, Discord, SSH) run **outside** pure decisions and DB transactions, reporting completions tagged by `(Machine, Target, Operation)`.
  5. Subscribers apply ordered revisioned updates after a snapshot and automatically fall back to a replacement snapshot on lag or gap; at equal revisions two clients agree on all server facts.
- **Strict relational SQLite v5 (`viz_relational_v5`, Wire v19):**
  - Managed via `sql.migrate(...)` in `STRICT` mode with `CHECK` constraints (`head.singleton = 1`, nullable `timers` kind constraints, NULL-safe `receipts` allocated/disposition constraints), real foreign keys, partial unique indexes (`threads_one_lead`, `turns_one_running`, `threads_one_discord_profile`), monotonic `INTEGER PRIMARY KEY AUTOINCREMENT` `entries.cursor`, and plain case-insensitive SQLite substring search (`instr(lower(e.body), lower($term)) > 0`, no FTS5 table).
  - Lazy startup hydration: hydrates `turn_attachments` only for live turns, hydrates only `pending` questions, and looks up historical `receipts` on demand in SQLite rather than loading unbounded history into RAM.
  - Normalized tables: `head`, `projects`, `threads`, `turns` (no `output` column; `entries.body` is authoritative), `queue`, `questions`, `question_choices`, `question_answer_fields`, `timers`, `timer_firings`, `watches`, `watch_targets`, `wakeup_deliveries`, `pending_wakeups`, `sessions`, `thread_usage`, `receipts`, `receipt_items`, `blobs`, owner-specific attachment FK tables (`entry_attachments`, `turn_attachments`, `queue_attachments`, `receipt_item_attachments`), and `entries`.
  - JSON in SQLite is reserved strictly for genuinely open-ended extension payloads (e.g. arbitrary ACP tool metadata), never for projects, threads, edits, or session bindings.
- **Readiness-driven runtime & zero invented caps:**
  - `std.sys.Poll` readiness loop + `ignore_sigpipe()` + long-poll `Request.Next { wait_ms }` with zero `Clock.sleep` loops anywhere in production runtime or CLI code.
  - Only 7 real external API / OS / fixed-ring constants remain (cut from 40 invented caps), mechanically enforced alongside pure-core `caps: []` and zero-sleep rules by `tools/guard.blood` in `just gate`.
  - Core, runtime, CLI, and `pkg/*` `package.blood` manifests split tests into `[.Test, .Leaf]` batches (`tools/lab` is a test/harness package) and library/runtime/lab packages use the official Blood `verify` package (no vendored `vendor/verify`).
- **Parse, don't validate:** Distinct `Copy, Eq, Hash` domain newtypes (`Machine`, `StoreId`, `Project`, `Thread`, `SessionId`, `Operation`, `Revision`, `EntryPos`, `Cursor`, `Timestamp`, `PeerId`), `BlobDigest` (`Eq, Ord, Hash, Show, bind.Pack`), compiler-enforced `@sealed` validated structs (`SafeRelPath`, `SshHost`, `SshUser`, `SshPort`, `RepoRoot`, `BranchName`, `CommitOid`, `SecretRef`, `MachineName`, `discord.BotToken`), `Option<T>` over sentinels, exhaustive enums, and `cli.Value` parsers at the CLI edge.
- **Crash-durable content-addressed blobs:** `BlobStore` writes through Blood 0.0.30's `std.sys.AtomicFile` (`0600`, `commit_durable(.Ordered)`) with parent/shard `sync_dir_os`, reads through `std.sys.Fs.read_regular_bounded_nofollow` (bounded leaf `O_NOFOLLOW` reads), sweeps leftover `.*.tmp.*` / `.*.blood-tmp-*` temp files under verified non-symlink shard directories during GC, and is verified across every disk-crash cut point with `std.sim.sim_fs_cut_sweep()` + `std.sim.SimDisk()`.

---

## 2. Package Boundaries & Standalone SDKs

Enforced by Blood manifests and `blood check --frozen`:

| Path & Package | Allowed App Deps | Caps | Owns |
| --- | --- | --- | --- |
| `src/core` (`viz.core`) | None | `[]` | Pure domain model (`viz.core`), server decisions/plans (`viz.core.server`), and client projection/federation (`viz.core.client`) |
| `src/runtime` (`viz.runtime`) | `viz.core`, `acp`, `discord` | Host subset | Wire protocol v19 (`@derive(bind.Pack)`, `FrameDecoder`, `serve_stdio`, `linear enum PeerTransport`, `PeerLink`, long-poll `Next`), `std.sys.Poll` + `ignore_sigpipe()` serve loop, unified `toml` config (`src/runtime/config.blood`), persistent SQLite v5 (`sql.Db`), locks, ACP workers, Git diffs/quotes/worktrees, blobs (`AtomicFile`), timers, Discord (`tls.Unaudited`), `systemd` `Type=notify` + watchdog |
| `src/cli` (`viz`, root `.`) | `viz.core`, `viz.runtime` | Host | Root composition (`VIZ_STATE`, `VIZ_CONFIG`, `VIZ_THREAD`), unified `@derive(cli.Command)` tree, `cli.Value` parsers, formatting, exit codes |
| `pkg/acp` (`acp`) | None | `[]` | Standalone ACP v1/v2 client protocol, streaming updates, permissions/forms/URLs, scripted agent double |
| `pkg/discord` (`discord`) | None | `[]` | Standalone Discord v10 gateway & REST client, rate-limit buckets, typed models, local double |
| `tools/lab` (`lab`) | `viz.core`, `viz.runtime`, `acp`, `discord` | Test/Host | Model/E2E/process acceptance tests and scripted agent |

### Standalone Libraries under `pkg/`

Reusable outside viz (no `viz.*` or `src/` deps even in tests; pure core with injected effects; exhaustive types, bounds, secret redaction, and deterministic test doubles included):

- **`pkg/acp` (`acp`, `caps: []`)** — ACP v1 and v2 client protocol, capability negotiation, session lifecycle/resume/load, typed streaming updates, permissions/forms/URLs, opt-in extensions (steering), scripted agent double (`acp.Script`).
- **`pkg/discord` (`discord`, `caps: []`)** — Discord v10 gateway heartbeat/resume/reconnect, REST sends/replies/reactions/history/files/typing, `ratelimit` buckets, typed models, local gateway+REST double.

---

## 3. Agent-Native CLI Design

Generated from one `@derive(cli.Command)` definition (`cli.parse`, `cli.help`, `cli.render_error`, `cli.complete`):

- **Conventions:** Primary target/prompt positional; all modifiers/scopes/pagination as `--flags`; universal `--json`; stdout strictly data, stderr strictly diagnostics; **server-assigned IDs only (no `--id` flag)**; exit codes `0` ok, `1` failure, `2` usage/unavailable, `3` refused/question, `4` connection lost, `5` cancelled, `6` interrupted, `124` timeout.
- **`VIZ_THREAD` caller identity:** Automatically injected into every ACP worker env, parsed once at `src/cli/main.blood` into `Option<Thread>`:
  - `viz run` / `viz thread create`: auto-defaults `--parent` to `VIZ_THREAD` and inherits its project (override with `--parent`, `--project`, or `--root`).
  - Read-only `viz show` / `viz thread show`: defaults `THREAD` to `VIZ_THREAD` when omitted.
  - Mutating/destructive commands (`send`, `stop`, `delete`, `archive`, `move`, `rename`): always require explicit `THREAD`.
  - Reactive watches (`viz watch`): automatically default `--from` to `VIZ_THREAD` when omitted.
- **Actual shipped commands:** `server run|stdio|logs|validate|connectors`, `run` (with `--worktree [--branch]`), `send` (threads & `discord:<channel_id>`), `read` (`discord:<channel_id>`), `react` (`discord:<channel_id>`), `stop`, `show`, `search`, `list`, `project`, `thread`, `models` (no `viz harnesses`), `usage`, `queue` (`list|edit|take|promote`), `questions`, `answer`, `tasks`, `blob` (`get|gc`), `git` (`diff|quote` only; no `git status|branches|files`), `worktree` (`create|remove`), `timer` (`add|set|list|cancel`), `bot` (`create|set|pause|resume|wipe`), `watch`, `wait`, `message`, `machines`, `completions`.

---

## 4. Execution Roadmap

### Completed
- [x] **Phase 0 (0a–0b):** Clean headless build root, package boundaries, `viz` naming.
- [x] **Phase 1 (1a–1d):** Core retry/dedup story, deterministic Lab loop & replay, durable Unix socket + SQLite store, standalone `pkg/acp` over real pipes.
- [x] **Phase 2a:** Projects, lead identities, threads, hierarchy, archive/restore, safe preview-confirmed deletion, transcript paging & search.
- [x] **Stdlib, Architecture & Verification Passes (F1, F2, S1–S8):**
  - Direct relational `STRICT` SQLite v5 (`viz_relational_v5`) with owner-specific attachment FK tables (`entry_attachments`, `turn_attachments`, `queue_attachments`, `receipt_item_attachments`), single-write streaming (`entries.body` authoritative, `turns.output` dropped), `AUTOINCREMENT` `entries.cursor`, NULL-safe receipt CHECKs, nullable timer columns, lazy receipt & turn-attachment hydration, and plain SQLite substring search (no FTS5).
  - Unified `toml` config loader in `src/runtime/config.blood` (no standalone `pkg/config`), collapsed CLI AST, `@derive(bind.Pack)` Wire v19 (slim `Reply` with BLAKE3 `CommandHash`, `sync_seq`, `SubmissionDisposition`, and `AllocatedResource`; `Delta.ThreadUpsert`; unbounded `Delta.TurnChunk` with byte `offset`; lightweight bounded-preview `Snapshot`; `std.VecDeque` delta ring; decoupled `Page`; long-poll `Request.Next { wait_ms }`; unified `Scope`; `linear enum PeerTransport`; unified `FrameDecoder` + `serve_stdio`), persistent `sql.sqlite.Open` layer, `std.sys.Poll` + `ignore_sigpipe()` readiness loop (zero sleep loops in production runtime/CLI), zero-clone `DeliveryPlan`, and zero invented caps (40 → 7 external API/OS/ring constants) mechanically enforced by `tools/guard.blood` in `just gate`.
  - Domain newtypes, `cli.Value` parsers, `VIZ_THREAD` injection, compiler-enforced `@sealed` validated structs (`SafeRelPath`, `SshHost`, `SshUser`, `SshPort`, `RepoRoot`, `BranchName`, `CommitOid`, `SecretRef`, `MachineName`, `discord.BotToken`), `std.sys.AtomicFile` + `read_regular_bounded_nofollow` + `CutSweep`/`SimDisk` crash-durability tests, `[.Test, .Leaf]` batches across core/runtime/CLI/`pkg/*` manifests, official Blood `verify` package (no vendored `vendor/verify`), real `verify.Model`/`Spec.explore`/`Spec.conform`/`ReachTracker`/`verify.breaks`/`verify.property` proofs across `viz.core`, `pkg/acp`, and `pkg/discord`, replayable delta-shrinking ASCII-opcode simulator (`tools/lab/sim_tests.blood`), and `just test-scrub` (`BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 BLOOD_NO_VERDICT_CACHE=1`).
- [x] **Phase 2b:** Dual-version ACP v1/v2 auto-negotiation & dynamic `configOptions`, multi-harness config/presets, `ProbeGen`-fenced discovery, mid-turn model/effort selection, bounded warm-session LRU/TTI (`pkg/cache`), structured context handoff & `SessionLost` recovery, exact `pkg/decimal` tree cost totals, and `viz models`/`usage`/`thread set`. *(Subscription quota drivers are deferred post-TUI.)*
- [x] **Phase 2c:** Server-owned lean 3-state steering & queueing (`Waiting`/`Steering`/`Halted`, `--queue`, `viz queue list|edit|take|promote`, `viz stop --tree` returning grouped halted items, `TakeBack` returning popped items + attachment slots directly), durable `STRICT` SQLite `questions` + `question_choices` + `question_answer_fields`, live ACP deferred permissions/forms/URL questions (`viz questions`, `viz answer`, exit `3` on pending question) with client `AnswerTracker`, background tools/terminals/notices/commands with session provenance & independent cancellation (`viz tasks --cancel`), and slash-input resolution (`--command`).
- [x] **Phase 2d:** Content-addressed blob store (`BlobDigest`, `BlobRef`, `AttachmentSlot`, `BlobLimits`, `BlobError`), `AtomicFile` + `read_regular_bounded_nofollow` durability, temp-file GC sweep, wire `PutBlob`/`GetBlob`/`CleanupBlobs`, durable `STRICT` SQLite (`blobs` + owner-specific attachment FK tables), ordered mixed attachments + ACP image block delivery with complete `[Attachment notices]` headers, and `--attach` on `viz run`/`viz send` plus `viz blob get|gc`.
- [x] **Phase 2e:** Read-only Git unified diffs and line quoting via Blood's `git`/`diff`/`walk` packages (`viz git diff|quote` across staged/unstaged/working-tree/commit/branch-range; zero shell-outs for reads), safe linked worktree lifecycle (`create_worktree` with disabled repo hooks & viz-only setup + timeout/cleanup, guarded `remove_worktree`), `viz worktree create|remove`, `viz run --worktree [--branch]`, and isolated temp-repo `@tag("host")` tests. *(Thin `git status|branches|files` CLI wrappers were intentionally omitted, and turn-snapshot diff APIs are deferred post-TUI.)*
- [x] **Phase 2f:** One-shot reminders and named repeating 5-field cron schedules (`TimerId`, `ScheduleName`, `TimerKind`, `TimerInfo`, `Scope`) wired end-to-end across contract, Wire v19, pure server, `STRICT` SQLite (`timers` + `timer_firings` `OccurrenceKey` deduplication), TZif-backed runtime tick loop (`serve.blood`), pure client, and `viz timer add|set|list|cancel` CLI.
- [x] **Phase 2g:** Project leads (`threads_one_lead` protection), persistent bots (`CreateBot`, `SetInstructions`), restart-durable `Pause`/`Resume` (suppressing automatic timers and wakeups), `Wipe` (`wipe_gen` + `context_since` boundary with warm ACP session eviction while substring search preserves pre-wipe history), attributed inter-thread `RelayMessage`, durable coalesced `WakeupKey`-deduplicated reactive parent & `--all`/`--any` watch subscriptions (`watches`, `watch_targets`, `pending_wakeups`, `wakeup_deliveries`), and `viz bot|watch|wait|message` CLI.
- [x] **Phase 2h:** Autonomous CLI Discord v10 connector wired end-to-end over standalone `pkg/discord` (`caps: []`, fixed-window rate-limit buckets in `std.SecureMap`, `verify` proofs) and Blood's `http` + `tls.Unaudited` behind `service DiscordTransport` (`LiveDiscordTransport` in production, private local transport layers in tests), 1:1 unique bot↔`DiscordProfile` binding (`threads_one_discord_profile`), Wire v19 `Connectors`/`DiscordSend`/`DiscordRead`/`DiscordReact` RPCs, `DiscordDriver` startup-loaded profiles/secrets + authorized inbound wakeups (neutralized quotes, pause-aware, zero automatic turn forwarding), and explicit CLI commands (`viz send|read|react discord:<channel_id>`) + `viz bot create/set --discord` + `viz server connectors`. *(Production audited TLS backend awaits deployment hardening.)*
- [x] **Phase 2i:** Multi-machine SSH federation wired end-to-end over `viz server stdio`, configurable `machine_id` with collision validation in `config.toml`, unified linear `PeerLink` (`Unix` | `Ssh`) with bounded timeouts and clean `defer` process teardown, global `--machine <name>` routing (with `VIZ_THREAD` remote collision safety and exit-2/exit-4 no-fallback diagnostics), `viz machines [--json]`, federated `--all-machines` on `viz list`/`viz search`/`viz project list` backed by `viz.core.client.FederatedClient`, and isolated real-process two-server SSH partition/reconnect tests (`tools/lab/host_stdio_tests.blood`).
- [x] **Phase 2j (cut):** Cross-machine thread moving was removed in favor of SSH federation (`--machine`, `--all-machines`); `viz thread move <THREAD> --dir <PATH> | --inherit` remains for local working-directory overrides.
- [x] **Phase 2k:** Startup-only validated configuration loading (`LoadedConfig` + `ServerOps`, fail-fast on invalid config) and offline `viz server validate`, structured offline-readable per-thread/server JSONL diagnostic logs (`ThreadLogStore` via `log` + `std.Log`, omitting prompts/answers/secrets by construction), lean `src/runtime/systemd.blood` `Type=notify` readiness and watchdog integration (no `LISTEN_FDS` socket activation or `viz.socket`), graceful shutdown, offline `viz server logs`, `--help`, `completions`, Nix/Home Manager support, and isolated real-process operational tests (`tools/lab/host_ops_tests.blood`).

### Deferred / Post-TUI Items
- Subscription quota/pace drivers (not shipped in current headless build).
- Turn-snapshot diff APIs (not shipped; `viz git diff|quote` covers working-tree, staged, unstaged, commit, and branch-range diffs).
- `journald` native log sink integration (current logs are structured per-thread/server JSONL files read offline via `viz server logs`).
- `LISTEN_FDS` socket activation / `viz.socket` (current `systemd.blood` implements `Type=notify` + watchdog only).
- Audited TLS backend (`tls.awslc`) replacing `tls.Unaudited` in production Discord transport.

---

## 5. Phase 3 · Headless Acceptance & Testing Contract

**No TUI or desktop code before Phase 3 passes.**

- **Testing ladder:**
  1. `verify.Model` + `verify.Spec.explore`/`conform`/`liveness` + `verify.ReachTracker` + `verify.breaks` + `verify.property` for stateful/protocol invariants (`viz.core` server admission/queue/questions/wakeups/sync, `pkg/acp` v1/v2 `Client`, `pkg/discord` gateway/buckets/`split_message`), plus the replayable delta-shrinking ASCII-opcode simulator (`tools/lab/sim_tests.blood`) and `just test-scrub` (`BLOOD_RT_SCRUB=1 BLOOD_RT_NOCACHE=1 BLOOD_NO_VERDICT_CACHE=1`).
  2. Simulation & crash-durability tests (`std.sim.sim_fs_cut_sweep()` + `std.sim.SimDisk()`, `sql.sqlite.Memory`, `std.sys.{MemFs,Clock.Fixed,Random.Fixed}`).
  3. Real isolated boundaries (`sql.sqlite.Open`, Unix sockets, ACP v1/v2 subprocess pipes, real temporary Git repos, isolated SSH) in `tools/lab/host_*_tests.blood` (`@tag("process")`).
- **Deliverables:**
  - [x] **3a · Cross-feature recovery (`tools/lab/host_acceptance_tests.blood`):** Project lead delegates local & remote worktree children with deleted-source attachments; disconnect, live deferred questions, second client answers with lost ack + idempotent retry, finishes, wakes lead once + watched remote completion; restart both servers and verify blobs, receipts, worktrees, federated search, and zero post-restart wakeups. Second scenario (`@tag("host")`) with persistent `sql.sqlite.Open`, one-shot + repeating timers, paused bot, and `acc_LocalDiscordTransport` layer across restarts.
  - [x] **3b · Isolation, test diet, verification & speed:** S1–S8 hardening complete, clean isolated temp paths across all suites, zero-lint/zero-violation `just gate` (`check`, `lint`, `guard`, `test all`, `test-cli`, `fmt-check`), `just test-scrub`, reproducible `nix build .#default && nix flake check`, and lean high-signal test suite.
  - [ ] **3c · Owner walkthrough:** Live CLI exercise, capability report, review steering/queue defaults and initial TUI scope — paused cleanly here right before Phase 4 TUI MVP begins.

---

## 6. Phases 4–6 · TUI MVP, Desktop MVP & Backlog

- **Phase 4 · TUI MVP (`src/tui`, using `tui`/`terminal`/`md`/`syntax`):** Fresh package consuming `viz.core` (`viz.core.client`) and `viz.runtime` (`viz.runtime.wire`). Local single-project MVP: start thread, edit/paste/send, stream, steer/queue, stop, switch threads, disconnect/recover. Review rows **T0–T4** one at a time with explicit owner sign-off.
- **Phase 5 · Desktop MVP (`src/desktop`, using `ui`/`ui.app`/`ui.desktop`/`ui.tokens`/`motion`):** Starts only after T4 acceptance. Native desktop presentation over the same client library and behavior; review rows **D0–D4** individually.
- **Phase 6 · Backlog (owner-chosen, TUI first then Desktop):** (1) Questions & forms, (2) Queue editing / tree cancel / attachments / tools, (3) Search / projects / remotes / models, (4) Git review / diff quoting / markdown / images / terminal panes, (5) Leads / bots / connectors / schedules / deferred quota drivers & turn-snapshot diffs.

---

## 7. Installation (Separate Owner-Directed Event)

Completing milestones never installs viz or resets user state. At install time: back up existing state, stop active services, initialize a fresh store in the configured XDG paths, refuse unexpected database formats with an actionable error (never wipe automatically), and verify activation, restart, and reconnect.
