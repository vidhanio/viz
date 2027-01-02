# viz — Architecture & Rebuild Plan

**Build the complete headless product first, on a razor-lean architecture we would genuinely be proud to maintain.** A person or agent can run viz, delegate work across local and remote machines, leave it working, reconnect from any client, and recover cleanly after disconnects or crashes. Only after the simplified architecture passes the VOPR full-system hammer and real-OS E2E acceptance do we start the TUI, followed by Desktop.

**Current status** — Headless Phase 0–3b exists and passes on `rebuild` (`f933613`: **30,490 prod LOC + 25,685 test LOC = 56,239 LOC**). Before locking the client protocol for Phase 4 TUI, owner + review alignment locked in **V2 Architectural Simplification (Waves R1–R6 below)** to eliminate the 7-hop SQLite↔RAM mirror tax, custom binary wire protocol, 1-slot ACP side-RPC bottleneck, dual CLI AST, manual Discord `RpcOp` poll machine, and narrow island test bloat — cutting prod code to **~16–18K LOC** and unifying verification around a **TigerBeetle-style VOPR hammer** running directly over real SQLite + HTTP/SSE + ACP + Client.

See [AGENTS.md](AGENTS.md) for coding standards and [plan-evidence.md](plan-evidence.md) for benchmarks and prior investigations.

---

## 1. Locked-In V2 Architectural Decisions

Every decision below is finalized (NO BACKWARDS COMPATIBILITY — pre-1.0 rebuild):

1. **SQLite IS the Single Source of Truth (3b — OpenCode style):**
   - **Delete** the 7-hop mirror (`PlanEffect` 27 variants, mirrored in-memory `State` copies of durable tables, and the 741-LOC `src/runtime/hydrate.blood` — **~2,200–2,800 prod LOC deleted**).
   - Server command & query handlers transact directly in `sql.Db` (`sql.tx_write`) using our existing `STRICT` relational SQLite schema (real foreign keys, partial unique indexes, `CHECK` constraints, idempotent `receipts`, plain SQLite substring search).
   - Each transaction returns the exact typed `Event`s to publish onto `http.SseHub` and a bounded in-memory `EventLog` ring (for `Last-Event-ID` / `?since=<seq>` incremental reconnect).
   - Only genuinely **ephemeral** runtime state lives in RAM: active worker processes (`WorkerSession`), `WarmPool`, and live ACP ephemeral activity (`tasks`, `notices`, `commands`).
   - **Package purity:** `src/core/model`, `src/core/client`, `pkg/acp`, and `pkg/discord` stay strictly `caps: []` with zero FFI. Server persistence/transactions live directly on `sql.Db` (tested deterministically with `sql.sqlite.Memory` and `std.sim.SimDisk`).

2. **Blood `http` + SSE Replaces Custom Binary Wire & Epoll Loop (2b):**
   - **Delete** all 2,105 LOC of `src/runtime/wire/{codec,socket,peer,ssh,transport}.blood` (Wire v25, `FrameDecoder`, `PeerLink`, `serve_stdio`, custom epoll peer buffers, and parked-peer bugs).
   - Serve HTTP/1.1 + SSE natively over `~/.local/state/viz/viz.sock` via Blood 0.0.30's **`http.BoundServer.bind_unix` + `.run_unix_on_signals`** (and optional TCP/Tailscale listener via `BoundServer.bind`), using:
     - **`http.Exchange`** for JSON REST endpoints, raw binary blob upload/download, and `Outcome.Sse` live event streams.
     - **`http.SseHub.Memory`** (`SseHub.MemoryWithKey` in deterministic tests) for pub/sub fan-out with built-in `OffloadWake` reactor wakeups and automatic `on_close` cleanup.
     - **`http.Ticker`** inside `BoundServer` to drive worker stepping, timers, wakeups, warm-pool sweep, and watchdog — shrinking `serve.blood` from **1,814 LOC → ~400 LOC**.
     - **`http.HttpStream.open_fd`** (over Unix `viz.sock`) and **`http.HttpStream.open`** (over remote HTTP/HTTPS URL) for unified client requests + `next_sse` streaming.
     - **`http.TestServer`** for zero-socket in-memory HTTP/1.1 + Exchange testing.
   - **Remote machines (`--machine`):**
     - **Direct HTTP URL** (`url = "http://100.x.y.z:7337"` or `"https://..."` with optional `token` secret) for Tailscale / WireGuard / LAN — zero SSH process spawn, native HTTP + SSE, ready for TUI/Desktop/mobile.
     - **Optional SSH Unix-socket forward** (`ssh = "user@box"`) via OpenSSH `ssh -N -o ExitOnForwardFailure=yes -o StreamLocalBindUnlink=yes -L <tmp_sock>:<remote_viz_sock>` (~80 LOC) — then talks the exact same `HttpStream.open_fd` over the forwarded local socket with zero `viz server stdio`, zero custom framing, and concurrent commands + SSE over one SSH tunnel!
   - **Incremental SSE reconnect:** `GET /v1/events?since=<seq>` (or `Last-Event-ID`) replays buffered `Event`s from the ring or signals `resync` when lagged/restarted; commands run independently over normal HTTP POST/GET without ever colliding with a parked stream.

3. **Single Daemon Binary + Structured `std.tasks` / `http.WorkerLane` for Discord (1b):**
   - Keep **one daemon binary** (`viz server run`) and keep `pkg/discord` (`caps: []`) standalone.
   - **Delete** the 1,407-LOC manual synchronous `RpcOp` poll state machine in `discord_runtime.blood` and the single blocking `live_rest_worker` in `discord_transport.blood`.
   - Offload `POST /v1/discord/{send,read,react}` through **`http.WorkerLane.FromPool`** / structured `std.tasks` per request awaiting `discord.BucketManager` permits — independent of Gateway `.Ready`, non-blocking across bots, cleanly cancellable on `SIGTERM`, and keeping DM channel resolution (`GET /channels/{id}`) as a straightforward 10-line sequential step instead of a multi-phase manual state machine!
   - Keep `tls.Unaudited` during rebuild (swap to `tls.awslc` + `crypto.awslc` at deployment hardening).

4. **NUKE `pkg/acp` 1-Slot Side RPC & CLI Dual AST (4):**
   - **`pkg/acp` concurrent request map:** Replace `primary: i64` + `side: Option<Pending>` in `pkg/acp/client.blood` with `in_flight: Map<RequestId, PendingCall>` (like Zed's official Rust `agent-client-protocol` SDK). Eliminates `SideOp` conflict juggling, `should_defer_dispatch()`, `evict_after_turn` hacks, and side-slot collisions by construction!
   - **Single CLI AST:** Collapse `src/cli/{types,args,parse}.blood` (currently 1,167 LOC on top of `schema.blood` 608 LOC) by dispatching directly off the `@derive(cli.Command)` enums, replacing 24 copy-pasted `impl cli.Value` boilerplate structs with shared refined/generic parsers (**-800 to -1,000 prod LOC**).

5. **Keep Reactive Watches + Full Product Feature Set (5):**
   - Keep all daily-use features: projects + leads, projectless threads, worktrees (`viz run --worktree [--branch]`), dual ACP v1/v2 + warm pool + A→B→A incremental handoff + slash-safe instructions, 3-state steering/queueing, deferred permissions/forms/URLs, background tools/terminals/notices/commands (`TaskSelector`), content-addressed blobs with per-occurrence metadata, one-shot & TZif cron timers, persistent bots (`pause`/`resume`/`wipe`), **reactive watches (`viz watch --all/--any`)**, automatic parent wakeups, `viz message`, `viz wait`, Discord connector (`viz discord send|read|react`), remote machines (`--machine`, `--all-machines`), systemd `Type=notify` + watchdog, and offline JSONL logs.
   - Because SQLite is SSOT, reactive watches drop their mirrored `SubscriptionBook` + `hydrate` sync logic and become simple SQL queries over `watches`, `watch_targets`, `pending_wakeups`, and `wakeup_deliveries`!

6. **TigerBeetle-Style VOPR Hammer + Aggressive Test Diet (5):**
   - Build **ONE unified deterministic system simulator** (`tools/lab/vopr_tests.blood`) hammering **the entire real stack together** in a single thread under `verify.simulate_with` + `verify.ReachTracker.assert_all()`:
     - **Real SQLite** (`sql.sqlite.Memory` AND `std.sim.SimDisk` crash/restart cuts!)
     - **Real Server Handlers + `http.TestServer` + `SseHub.MemoryWithKey`**
     - **Real `viz.core.client.Client`** (live subscriber + flaky subscriber with random drops/overflows/reconnects)
     - **Real `WorkerSession` + `acp.Client` (v1 & v2) + `ConfigSyncState` + `WarmPool` + `build_handoff` + `is_literal_slash_command`**
     - **Adversarial pure ACP agent double** (out-of-order responses, colliding tool+terminal IDs, complete-races-cancel, hanging/refused steer & cancel RPCs, mid-turn `SessionLost`, partial `configOptions`, A→B→A switches, slash commands)
     - **Virtual clock** driving timers, warm-pool expiry, and side-RPC timeouts
   - Assert **universal end-to-end invariants on EVERY step**:
     1. **Client ↔ Server exact convergence:** whenever `!client.needs_snapshot()` and synced to latest `seq`, `client.view` matches a fresh server projection from SQLite field-for-field.
     2. **Crash/Restart durability (`SimDisk`):** dropping all RAM state and reopening SQLite never loses committed turns, queue items, receipts, sessions, timers, watches, wakeups, or attachments, and never resurrects completed work.
     3. **Queue/Halt law:** `!(idle && halted && has_waiting)` across all combinations of `Stop`, `Send`, `Queue`, `AskQuestion`, `Answer`, `Steer`, `Timer`, and `Wakeup`.
     4. **Steering truthfulness:** every `SteeringResolved` event matches the actual post-tx SQLite `queue` state (`.Confirmed` ⇒ absent & indexed in `entries`; `.Missed` ⇒ `.Waiting`; `.Halted` ⇒ `.Halted`).
     5. **Task terminal monotonicity:** terminal tasks (`.Completed | .Failed | .Cancelled`) never revert or become `cancellable: true` on server OR subscribed clients.
     6. **Worker/Catalog/WarmPool invariants:** no idle worker exists for deleted/wiped threads; idle worker `cwd`/`instructions`/`harness` match SQLite; `WarmPool` never evicts a worker with active turns, inquiries, or in-flight RPCs; unanswered RPC timeouts retire wedged sessions so threads never wedge permanently.
     7. **Context & Instruction delivery:** A→B→A resumed sessions receive B's intervening turns once; `/review` preserves pending instructions/handoff; `/tmp/path` delivers instructions immediately; mid-turn `SessionLost` persists its new session binding.
     8. **Watch/Wakeup liveness & pause safety:** paused threads suppress wakeups/timers; resumed threads don't flood with suppressed events; active `--all`/`--any` watches wake once when satisfied.
     9. **`rt.assert_all()`:** verifies every adversarial branch was actually reached during the campaign.
   - **Aggressive Test Diet:** Once VOPR + real-OS E2E (including real `SIGKILL` daemon crash recovery!) are green, delete the ~8,000–12,000 LOC of narrow overlapping island unit tests that VOPR strictly subsumes, keeping only:
     1. VOPR full-system hammer (`tools/lab/vopr_tests.blood`)
     2. Pure SDK tests (`pkg/acp`, `pkg/discord`)
     3. Thin adapter/crash tests (`SimDisk` blob/SQLite cuts, worktree git subprocesses, TZif/cron parser, config parser)
     4. Focused real-process CLI & `SIGKILL` E2E tests (`tools/lab/host_*_tests.blood`).

---

## 2. Target Package Boundaries & Module Layout

Enforced by Blood manifests, `blood check --frozen`, and `tools/guard.blood` (zero `allow_ffi: true` grants in `workspace.blood`):

| Path & Package | Allowed App Deps | Caps | Owns |
| --- | --- | --- | --- |
| `src/core` (`viz.core`) | None | `[]` | Pure domain model (`@sealed` refined types, `Catalog`, `Turn`, `QueueItem`, `PendingQuestion`, `BackgroundTask`, `TimerInfo`, `WatchInfo`, `Event`, `Snapshot`, `AgentCatalog.validate_selection`) + pure `viz.core.client` (`Client`, `FederatedClient`, `AnswerTracker`, incremental SSE projection) |
| `pkg/acp` (`acp`) | None | `[]` | Pure standalone ACP v1/v2 client protocol with concurrent `Map<RequestId, PendingCall>`, streaming updates, permissions/forms/URLs, opt-in steering |
| `pkg/discord` (`discord`) | None | `[]` | Pure standalone Discord v10 gateway & REST client, fixed-window rate-limit buckets, typed models |
| `src/runtime` (`viz.runtime`) | `viz.core`, `acp`, `discord` | Host subset | SQLite-as-SSOT transactional engine (`sql.Db`, `STRICT` schema, receipts, turns, queue, questions, timers, watches, wakeups, blobs, usage, history), `http.BoundServer` (`run_unix_on_signals` + `Exchange` + `SseHub` + `Ticker` + `WorkerLane`), unified HTTP+SSE client (`HttpStream.open_fd`/`open` + optional SSH `-L` forward), pure `WorkerSession` + thin `Worker` pipe adapter, `WarmPool`, `toml` config, lean `worktree.blood`, `DiscordDriver` over `std.tasks`/`WorkerLane`, `log.File` sink, `systemd` `Type=notify` + watchdog |
| `src/cli` (`viz`, root `.`) | `viz.core`, `viz.runtime` | Host | Root composition (`VIZ_STATE`, `VIZ_CONFIG`, `VIZ_THREAD`), single-AST `@derive(cli.Command)` dispatch, minimal `cli.Value` parsers, formatting, exit codes |
| `tools/lab` (`lab`) | `viz.core`, `viz.runtime`, `acp`, `discord` | Test/Host | TigerBeetle-style VOPR simulator (`vopr_tests.blood`), pure ACP/Discord doubles, and real-process CLI + `SIGKILL` E2E tests |

### Target LOC Budget (vs `f933613` Baseline)

| Area | Current (`f933613`) | Target After R1–R6 | Delta |
|---|---:|---:|---:|
| `src/core` prod | 7,097 | ~3,200 | **-3,900** (server moves to SQLite-SSOT) |
| `src/runtime` prod | 13,700 | ~8,800 | **-4,900** (no `wire/`, `hydrate`, `RpcOp`, smaller `serve`) |
| `src/cli` prod | 6,078 | ~4,200 | **-1,900** (single AST, shared parsers, HTTP client) |
| `pkg/acp` + `pkg/discord` prod | 3,638 | ~3,400 | **-240** (request map cleanup) |
| **Total Prod LOC** | **30,490** | **~16,500–19,500** | **~-11,000 to -14,000 LOC (-40%)** |
| **Total Test LOC** | **25,685** | **~12,000–15,000** | **~-11,000 LOC** (VOPR replaces island tests) |

---

## 3. Agent-Native CLI & HTTP/SSE Contract

### CLI Conventions (Unchanged)
- Primary target/prompt positional; modifiers/scopes/pagination as `--flags`; universal `--json`; stdout strictly data, stderr strictly diagnostics; **server-assigned IDs only**; literal prompt text with no CLI slash-command interpreter; exit codes `0` ok, `1` failure, `2` usage/unavailable, `3` refused/question, `4` connection lost, `5` cancelled, `6` interrupted, `78` config error, `124` timeout.
- **`VIZ_THREAD` caller identity:** Automatically injected into every ACP worker env, parsed once at `src/cli/main.blood` into `Option<Thread>`. Auto-defaults `--parent`/project on `run`/`thread create`, read-only `THREAD` on `show`/`thread show`, `--from` on `watch`/`message`; mutating commands require explicit `THREAD`.
- **Shipped commands (15 human/ops commands; agents use `/mcp`):** `server run|validate|logs|platforms`, `mcp`, `run` (`--worktree [--branch]`), `send`, `stop`, `show` (`--activity`), `list`, `search`, `wait`, `project`, `captain` (`create|set|pause|resume|wipe|settle|take-over|give-back`), `thread`, `questions`/`answer`, `models`/`machines`, `completions`. *(Removed: `server stdio`, `bot`, `server connectors`, `discord`, `queue`, `tasks`, `usage`, `timer`, `watch`, `message`, `blob`.)*

### HTTP/1.1 + SSE API (`/v1/...`)
- **Transport:** Unix socket `<VIZ_STATE>/viz.sock` (`http.BoundServer.bind_unix` + `.run_unix_on_signals`) plus optional configured TCP `listen = "127.0.0.1:7337"` / Tailscale bind with optional bearer token auth.
- **Idempotency:** Mutating endpoints accept an `Idempotency-Key` header (`<session>:<sequence>`) checked atomically against SQLite `receipts` (exact same retry/dedup semantics as before!).
- **Endpoints:**
  - `GET /v1/health` — machine ID, store instance ID, protocol version, capabilities
  - `GET /v1/snapshot` — current compact projection (catalog, active turns, queue, pending questions, live tasks/commands, timers, watches, agents — no unbounded historical/terminal clutter)
  - `GET /v1/events?since=<seq>` (or `Last-Event-ID`) — `text/event-stream` (`Outcome.Sse` via `SseHub`) pushing ordered `Event` JSON frames (`seq` as SSE `id:`), emitting `event: resync` if client lagged past ring or server restarted
  - `POST /v1/commands` (or typed resource routes `/v1/projects`, `/v1/threads`, `/v1/threads/{id}/send`, `/v1/threads/{id}/queue`, `/v1/threads/{id}/stop`, `/v1/threads/{id}/questions/{qid}/answer`, `/v1/threads/{id}/tasks/cancel`, `/v1/timers`, `/v1/watches`, `/v1/messages`) — transactional SQLite mutation returning typed JSON reply + `sync_seq`
  - `GET /v1/history` — paginated transcript & substring search directly from SQLite `entries`
  - `GET /v1/usage` — scoped token + exact decimal cost summary from SQLite `thread_usage`
  - `POST /v1/blobs`, `GET /v1/blobs/{digest}`, `POST /v1/blobs/gc` — raw binary blob ingest/fetch/GC
  - `GET /v1/connectors`, `POST /v1/discord/{send,read,react}` — offloaded via `http.WorkerLane` / `std.tasks`

---

## 4. V2 Execution Roadmap (Waves R1–R6, Before Phase 4 TUI)

Every wave finishes with `just gate` (0 lint findings, 0 guard violations), `just test-scrub`, and `nix build .#default --no-link && nix flake check`:

- [x] **Wave R1 · `pkg/acp` Concurrent Request Map:**
  Replace `primary + side: Option<Pending>` in `pkg/acp/client.blood` with `in_flight: Map<RequestId, PendingCall>`. Simplify `WorkerSession` (delete `SideOp` collision juggling, `should_defer_dispatch`, and side-wedge `evict_after_turn`). Verify all ACP v1/v2 & worker tests green.
- [x] **Wave R2 · SQLite-as-Single-Source-of-Truth (`3b`):**
  Move server decision/mutation handlers onto direct `sql.tx_write` transactions in `src/runtime/db/` (reusing our `STRICT` SQLite schema, returning `(Reply, Vec<Event>)` directly from each transaction). Delete `PlanEffect`, mirrored durable `State` fields, and `src/runtime/hydrate.blood` (**-5,691 net LOC**, `prod: 29,016 LOC`). Keep `src/core/model` & `src/core/client` strictly `caps: []` and keep `sim_tests.blood` driving real `sql.sqlite.Memory`. Update `AGENTS.md` rule #6/#7 to match.
- [x] **Wave R3 · Blood `http` + `SseHub` + `WorkerLane` Transport (`2b` + `1b`) & Single `std.Json` Codec:**
  Deleted `src/runtime/wire/` (2,105 prod + 960 test LOC), `bind.Pack`, custom epoll/parked-peer loop, manual Discord `RpcOp` poll state machine, and `viz server stdio`. Replaced with `http.BoundServer.bind_unix` + `.run_unix_on_signals`, `http.Exchange`, `http.SseHub.MemoryWithKey`, `http.Ticker`, `http.WorkerLane.FromPool`, optional authenticated TCP proxy (`[server]`), generic `ConnectorHub`, and unified `HttpClient` + `EventStream` (`HttpStream.open_fd`/`open` + SSH `-L` forward). (`prod: 27,953 LOC, tests: 18,951 LOC`, `-9,271` LOC total vs `f933613`).
- [x] **Wave R4 · CLI Single-AST Collapse (`4`) & HTTP+SSE Cutover:**
  Collapsed `src/cli/{types,args,parse}.blood` to dispatch directly off `@derive(cli.Command)`, moved `cli.Value` impls onto domain types, deleted `args.blood`, and wired all CLI commands onto `HttpClient` + `EventStream`.
- [x] **Wave R5 · SQLite Hot-Path Root-Cause Fixes + TigerBeetle-Style VOPR Hammer + Aggressive Test Diet (`5`):**
  Eliminated SQLite hot-path bottlenecks with measured release speedups (`turn_chunks` O(1) streaming 3.6×–9.1×, O(1) queue enqueue 3.5×–4.1×, non-partial covering indexes for `bsqlite`, 1–2 query subtree walk 8.6×, read-only idle `tick_probe` 8.3×). Built `tools/lab/vopr_tests.blood` hammering real SQLite (`sql.sqlite.Memory` + `SimDisk` crash/restart cuts) + real `http.TestServer` + `SseHub.MemoryWithKey` + live/flaky `Client` + `WorkerSession` + `acp.Client` + `WarmPool` under `verify.simulate_with` + `rt.assert_all()` (caught & fixed post-turn `Intent.Select` warm-pool retirement bug in `serve.blood`), added real-process `SIGKILL` recovery E2E (`host_acceptance_tests.blood`), and pruned `-4,983` LOC of subsumed island tests (`28,163` prod + `16,584` test = `-11,428` net LOC vs `f933613`).
- [x] **Wave R6 · Unbiased Cold-Read Verification, ACP/DST Unification & Pause Before TUI:**
  Ran fresh zero-context Astra 6.3 (`452`) + Neon (`453`) cold-read audits and fixed every confirmed P0/P1/P2 finding at the root cause: single-owner steering by `QueueId`, premature ACP `.Ended` guard, complete `agent_message` text projection, side-RPC inquiry withdrawal + dynamic command offers, 4 ACP client state-machine fixes, unthrottled worker stdin/stdout/stderr I/O, Discord out-of-order bucket generation/embargo & deadline propagation & clean WS shutdown, non-loopback `[server] listen` auth & SSH option ordering + absolute `remote_sock`, worktree timeout rollback, lock-free systemd notify, SSE `EventIncarnation` + `hello` no-id + `on_send` ordering + `apply_sse_frame`, item-level queue `Delta`s, exact `stop` targeting, DM wakeup sender identity, aligned `tick_probe` + single-tx `JOIN` `read_history`, deleted dead `TimerBook` (~300 LOC) + rewrote `timers_tests.blood` against `Store.tick_timers`, `TcpProxyExchange` on `http.WorkerPool` + `Outcome.Pull`, pure-Blood `http.tls.Live` for `https://`, removed artificial 256 MiB / 4 MiB local caps, and CLI fast-steering/`viz wait --timeout`/`viz run -`/cursor/JSON fixes. Unified `AcpSession` + `AcpRunner` + `AcpTransport` (`ProcessAcpTransport`/`DstAcpTransport`) + `AcpPool` (eliminating `warm.blood` and the 200 Hz `Store.snapshot()` storm in `serve.blood`), replaced `vopr_tests.blood` with Blood-native `tools/lab/dst_tests.blood` driving production `serve.blood` directly (7 pinned regressions, 5-mutant `verify.breaks` mutation gate, real `SimDisk` power-loss durability, heal-and-drain liveness tail, post-state `ReachKind.Always`/`Sometimes`), enabled `blood-lint.json` (`lexicon: true`), deleted all dead code in `src/`, and promoted `just dead` (`0` dead) into `just gate`. Verified `just gate` (`147/147` + `28/28`, `0` lint, `0` dead, `0` guard), `just test-scrub` (`--guard`, `147/147`), `nix build .#default --no-link`, and `nix flake check` 100% green (`prod: 28,986 LOC, tests: 18,713 LOC` — down `-8,476` net LOC from `f933613` while adding full DST + mutation gate + E2E coverage). **Paused at Phase 3c · Owner Walkthrough right before Phase 4 TUI MVP.**

### Post-R6 Roadmap · `platform` + Unified `Captain` + Minimal `/mcp` + Slim CLI (Waves P1–P4, Before Phase 4 TUI)

Grounded directly in live `pingdotgg/t3code` Captains (`captain.ts`, `CaptainReplyReactor.ts`, `captainTools.ts`, `toolkits/message/*`, `ClaudeAdapter.ts`, `CodexAdapter.ts`, `AcpMcpStdioBridge.ts`), Capy (`capy.ai` `CREW.md` / `AGENTS.md`), and Blood 0.0.30's `mcp` / `mcp.http` / `mcp.stdio` (zero backwards compatibility):

- [x] **Wave P1 · `connector` → `platform` + Unified `Captain` Core, SQLite SSOT, 3-Layer Instructions & Lifecycle:**
  Rename `connector` → `platform` globally (`PlatformKind`, `PlatformProfile`, `PlatformRef`, `platform_bindings`, `PlatformHub`, `[platforms.discord.<profile>]`, `/v1/platforms/...`, `nix/home-module.nix`). Collapse `ThreadKind.{Thread, Lead, Bot}` → `ThreadKind.{Thread, Captain}` (projects auto-create a default `Captain`; projectless `Captain`s act as persistent personal multi-platform assistants). Add relational Captain schema (`captain_thread_id`, `crew_instructions`, `instructions_rev`, `crew_instructions_rev`, `status_text`, `settled_at`, `last_news_at`, `turns.{origin,quiet}`, `queue.origin`, `entries.captain_message`, `questions.blocking`, `sessions.{brief_rev,brief_file_mtime,crew_rev}`, `captain_notices`), 3-layer instruction engine (`captain_prompt.blood`: built-in `CAPTAIN_BRIEF` + `$VIZ_STATE/captain-instructions.md` override + per-Captain `instructions` + Capy `crew_instructions` inheritance + edit/session-switch re-injection + per-message 2-line `with_captain_note` + untold-move/direct-worker-chat notices), Captain lifecycle mechanics (unread-user interlock, one-shot anti-silence reminder, status auto-clear, `settled_at` auto-unsettle on news/descendant questions, 1s move-settle coalescing, descendant subtree question query), and `[harnesses.<name>]` `captain_args`/`captain_env`.
- [x] **Wave P2 · `pkg/acp` `McpServer` + Canonical `/mcp` Server + Loopback Proxy + `viz mcp` Stdio Bridge:**
  Replace `priv mcp_servers: Vec<Empty>` in `pkg/acp` with typed `acp.McpServer` (`.Http` | `.Stdio`). Add pure-Blood `mcp`, `mcp.http`, `mcp.stdio` to manifests + `package.lock`. Mount ONE canonical `mcp.http.Server` (`src/runtime/mcp_server.blood`) on `VizExchange` at `/mcp` with curated minimal tools (`message_user` with `platform?` + unread-user interlock + non-blocking `question`, `set_status`, `captain_thread`, `crew_rules`, `delegate`, `send_thread`, `read_thread`, `search_threads`, `list_threads`, `capabilities`, `stop_thread`, `watch_threads`, `schedule`, `pending_questions`, `platform_action`, `message_thread`), Captain allowlist enforcement, and `readOnlyHint`/`anthropic/alwaysLoad` annotations. Wire automatic loopback `127.0.0.1:0` authenticated HTTP MCP proxy for `caps.mcp_http == true` ACP agents + `viz mcp [--thread <id>]` stdio bridge (`mcp.stdio`) for `caps.mcp_http == false` agents & external clients.
- [x] **Wave P3 · Slim Human/Ops CLI Cut:**
  Deleted agent-only CLI subcommands (`discord`, `watch`, `message`, `queue`, `tasks`, `blob`, `timer`, `usage`, `bot`) along with `src/cli/{platforms,queue,timers,usage}.blood`, `tools/lab/host_queue_tests.blood`, dead `HttpClient.discord_*` methods, and dead CLI-only `src/core` helpers; kept crisp 15-command human/ops CLI (`server`, `mcp`, `run`, `send`, `stop`, `show --activity`, `list`, `search`, `wait`, `project`, `captain`, `thread`, `questions`/`answer`, `models`/`machines`, `completions`).
- [x] **Wave P4 · Captain & MCP DST + Mutation Gate + Real-Process E2E + Cold Read:**
  Extended `tools/lab/dst_tests.blood` (`56` in-memory + `5` SimDisk = `61` post-state reach sites, `13` pinned regressions, strict final quiescence in `dst_heal_and_drain`, zero swallowed SQL errors, 2-worker sliding-window `MOVED_PROMPT` coalescing, full `/mcp` tool suite + Captain lifecycle invariants) and `dst_mutation_gate` (`9` real production-path in-loop mutants caught by `verify.breaks` + `verify.all_break`), added off-reactor async MCP pipeline + `McpTokenKey` constant-time verification tests (`CaptainExternalSend` policy precheck + question formatting, `PlatformAction`, `DelegateWorktree` admission + GC pin + `UnadmittedWorktree` cancel rollback), hardened real-process HTTP & stdio MCP E2E tests (`host_acp_tests.blood` Captain CLI privacy + `viz answer` waking `CaptainAsk`, Unix socket connect readiness in `proc_harness.blood`, deterministic `/proc/net/unix` readiness polling in `host_cli_tests.blood`), pruned subsumed island/echo tests (`captain_lifecycle_tests.blood`, `host_questions_tests.blood`, `drt_with_runtime` dedup, sleep-30 removal), ran fresh zero-context Astra 6.3 + Neon cold-read audits and fixed every confirmed finding across Batches A–C. Verified `just gate` (`153/153` + `25/25`, `0` lint, `0` dead, `0` guard), `just test-scrub` (`--guard`), 3-seed DST sweep (`101`/`202`/`303`), `nix build .#default --no-link`, and `nix flake check` 100% green (`prod: 32,815 LOC, tests: 21,552 LOC`). **Paused before Phase 4 TUI MVP.**

---

## 5. Phases 4–6 · TUI MVP, Desktop MVP & Backlog (Paused Until R6 Complete)

- **Phase 4 · TUI MVP (`src/tui`, using `tui`/`terminal`/`md`/`syntax`):** Fresh package consuming `viz.core.client` over the HTTP+SSE client (`GET /v1/events?since=...` + HTTP commands on one machine or federated machines). Local single-project MVP: start thread, edit/paste/send, stream, steer/queue, stop, switch threads, disconnect/recover. Review rows **T0–T4** one at a time with explicit owner sign-off.
- **Phase 5 · Desktop MVP (`src/desktop`, using `ui`/`ui.app`/`ui.desktop`/`ui.tokens`/`motion`):** Starts only after T4 acceptance. Native desktop presentation over the same HTTP+SSE client library; review rows **D0–D4** individually.
- **Phase 6 · Backlog (owner-chosen, TUI first then Desktop):** (1) Questions & forms, (2) Queue editing / tree cancel / attachments / tools, (3) Search / projects / remotes / models, (4) Git review / diff quoting / markdown / images / terminal panes, (5) Leads / bots / connectors / schedules / deferred quota drivers (`tls.awslc` deployment hardening).

---

## 6. Installation (Separate Owner-Directed Event)

Completing milestones never installs viz or resets user state. At install time: back up existing state, stop active services, initialize a fresh store in the configured XDG paths, refuse unexpected database formats with an actionable error (never wipe automatically), and verify activation, restart, and reconnect.
