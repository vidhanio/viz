# viz — Architecture & Rebuild Plan

**Build the complete headless product first.** A person or agent can run viz, delegate work across local and remote machines, leave it working, reconnect from any client, and recover cleanly after disconnects or restarts. Only after the headless server, client library, and CLI pass acceptance across the full feature set do we start the TUI, followed by Desktop.

**Current status** — Phase 0, Phase 1 (1a–1d), Foundation Polish (**F1** relational `STRICT` SQLite + FTS5, **F2** domain newtypes + `cli.Value` + `VIZ_THREAD`), and **all Phase 2 rows (2a–2k)** (server-owned steering & queueing, promote/takeback, tree stop, live deferred permissions/forms/URL questions with idempotent receipts & client `AnswerTracker`, background tasks/notices/commands with session provenance & independent cancellation, slash-input resolution, content-addressed blob storage with STRICT SQLite `blobs`/`attachment_refs`, ordered mixed attachments, ACP image blocks + fallback notices, Git repository inspection/diff/line-quoting, `ReviewSession` generation fencing & authorship, safe linked worktree create/setup/copy/preview/remove and `viz run --worktree`, one-shot reminders & named repeating TZif cron schedules with atomic SQLite firing deduplication, project leads, persistent bots, pause/resume across restart, wipe context boundaries with preserved FTS5 search, attributed inter-thread messages, durable reactive parent & `--all`/`--any` watch wakeups, blocking `viz wait`, Discord v10 end-to-end connector over standalone `pkg/discord` + Blood `http`/`tls` behind `service DiscordTransport` with 1:1 bot↔`DiscordProfile` SQLite/server uniqueness, `viz bot create/set --discord`, live `viz server connectors`, inbound policy/quote-neutralization/pause-aware routing, chunked secret-scrubbed replies, live reload/revocation, multi-machine SSH federation over `viz server stdio` with `machine_id` config, unified `PeerLink`, global `--machine <name>` routing with `VIZ_THREAD` collision safety, `viz machines`, federated `--all-machines` `list`/`search`/`project list` backed by `FederatedClient` with partition hiding & explicit `missed_machines` reporting, cross-machine thread move & durable adoption over wire v12 with Git bundle + dirty/deleted work + timers + transcript handoff + single-owner freeze + idempotent `--transfer-id` retry/abort & forwarding pointers, and live config validation/reload, privacy-enforcing offline-readable per-thread/server diagnostic logs, live systemd readiness/watchdog/socket-activation bridge, ordered zero-leak graceful shutdown, offline `viz server logs`/`viz server validate`, and Nix/Home Manager packaging) are complete.
Next: **Phase 3 (Headless Acceptance & Testing Contract)**.

See [AGENTS.md](AGENTS.md) for coding standards and [plan-evidence.md](plan-evidence.md) for benchmarks and prior investigations.

---

## 1. Core Architecture & Product Model

Everything in viz builds on five orthogonal primitives:

1. **Machine (`Machine` + stable `StoreId`)** — One authoritative daemon owning one SQLite DB, one working filesystem, its local Git repos, blobs, and agent child processes. Clients key everything by composite `(Machine, LocalId)` (inspired by T3 Code) so local and remote work share one model with no second execution path for SSH.
2. **Project (`Project`)** — A directory/repository root with a name, absolute working path, and one permanent **Lead** identity (enforced by a unique partial index in SQLite).
3. **Thread (`Thread`)** — Sequential per-machine positive integer (`1, 2, 292`) for effortless CLI/human use, never reused after deletion, typed as a `Thread` newtype. Supports `kind IN ('thread', 'lead', 'bot')`, optional `parent: Option<Thread>`, optional directory override (`Option<AbsPath>`), and per-harness `sessions(thread_id, harness)` so switching harnesses and back preserves session IDs and settings.
4. **Turn + Queue (Server-Owned Execution)** — At most one active turn per thread (enforced by SQLite partial unique index), an ordered durable `queue` handling both **steer** and **queue** intents solely on the server, and structured **Entries** (prompt, assistant text, tools, usage, notices, questions, status).
5. **Subscriptions & Wakeups (Agent-Native Orchestration)** — Durable server-owned parent/watch subscriptions. Delegated children (`viz run --detach`, automatically parented via `VIZ_THREAD`) wake their parent **once** on actionable transitions (`completed`, `failed`, `cancelled`, `interrupted`, `question`), coalescing concurrent completions and respecting `paused`.

### Invariants

- **Keep installed paths:** Honor `VIZ_STATE` and `VIZ_CONFIG` with XDG defaults (`~/.local/state/viz`, `~/.config/viz/config.toml`), `viz.sock`, `viz.service`, and `viz.socket`. Never reset existing data automatically or touch user state during development.
- **One Sans-I/O path through production and simulation:**
  1. Client assigns one `Operation` ID per intent (retried with the same ID; fresh identical prompt gets a new ID). Disconnect never cancels work.
  2. Pure synchronous `State.decide` / `State.plan_*` validates against a versioned read with zero `State.clone()` and zero I/O.
  3. Runtime persists state, receipt, revision, and pending work atomically in one SQLite transaction on a single persistent `sql.sqlite.Open` layer (locked via `StoreLock` before opening SQLite or binding the socket), then commits the version-checked plan in place.
  4. External drivers (ACP, Git, timers, Discord, SSH) run **outside** pure decisions and DB transactions, reporting completions tagged by `(Machine, Target, Operation)`.
  5. Subscribers apply ordered revisioned updates after a snapshot and automatically fall back to a replacement snapshot on lag or gap; at equal revisions two clients agree on all server facts.
- **Strict relational SQLite (zero JSON blobs for structured domain fields):**
  - Managed via `sql.migrate(...)` in `STRICT` mode with `CHECK` constraints, foreign keys, partial unique indexes (`threads_lead`, `turns_one_running`), and an **FTS5** virtual table (`search`) for fast full-text queries.
  - Core tables: `projects`, `threads`, `turns`, `entries`, `sessions`, `receipts`, `deliveries`, plus `queue` (2c), `blobs` (2d), `timers` (2f), `subscriptions` (2g), `connections` (2h), `machines` (2i).
  - JSON in SQLite is reserved strictly for genuinely open-ended extension payloads (e.g. arbitrary ACP tool metadata), never for projects, threads, edits, or session bindings.
- **Parse, don't validate:** Distinct `Copy, Eq, Hash` newtypes (`Machine`, `StoreId`, `Project`, `Thread`, `SessionId`, `Operation`, `Revision`, `EntryPos`, `Cursor`, `Timestamp`, `PeerId`, `BlobDigest`), `Option<T>` instead of `0`/`""` sentinels, exhaustive enums instead of magic strings, and `cli.Value` parsers at the CLI edge.

---

## 2. Package Boundaries & Standalone SDKs

Enforced by Blood manifests and [tools/lab/boundaries_tests.blood](tools/lab/boundaries_tests.blood):

| Path & Package | Allowed App Deps | Caps | Owns |
| --- | --- | --- | --- |
| `src/contract` (`viz.contract`) | None | `[]` | Pure domain newtypes and shared `@derive(bind.Pack)` values |
| `src/server` (`viz.server`) | Contract | `[]` | Pure decisions, `Plan`/`DeliveryPlan`, queue/steering/lifecycle rules |
| `src/client` (`viz.client`) | Contract | `[]` | Public client API, pure projection, reconciliation, resync/retry policy |
| `src/transport` (`viz.transport`) | Contract | `[]` | Framing, limits, `bind.Pack` over `viz.contract`, Unix socket & SSH streams |
| `src/runtime` (`viz.runtime`) | Server, Contract, Transport, `acp` | Host subset | Persistent SQLite (`sql.Db`), locks, ACP workers, Git, blobs, timers, connectors |
| `src/connection` (`viz.connection`) | Client, Contract, Transport | `[]` | Client connection driver delivering replies and ordered events |
| `src/cli` (`viz.cli`) | Client, Connection | `[]` | Unified `@derive(cli.Command)` tree, `cli.Value` parsers, formatting, exit codes |
| `app/` (`viz`) | Runtime, CLI (later TUI/Desktop) | Host | Root composition (`VIZ_STATE`, `VIZ_CONFIG`, `VIZ_THREAD`), live layers |
| `tools/lab` (`lab`) | Both sides & drivers | Test/Host | Deterministic simulation, replay (`just replay FILE`), scripted agent |

### Standalone Libraries under `pkg/`

Reusable outside viz (no `viz.*` or `src/` deps even in tests; pure core with injected effects; exhaustive types, bounds, secret redaction, and deterministic test doubles included):

- **`pkg/acp` (`acp`, `caps: []`)** — ACP v1 and v2 client protocol, capability negotiation, session lifecycle/resume/load, typed streaming updates, permissions/forms/URLs, opt-in extensions (steering), scripted agent double (`acp.Script`).
- **`pkg/discord` (`discord`, starts in 2h)** — Discord v10 gateway heartbeat/resume/reconnect, REST sends/replies/reactions/history/files/typing, `ratelimit` buckets, typed models, local gateway+REST double (live sends opt-in only).
- **`pkg/systemd` (small audited package in 2k)** — `sd_notify` / socket activation / journald behind a narrow interface (no official Blood systemd package exists).

---

## 3. Agent-Native CLI Design

Generated from one `@derive(cli.Command)` definition (`cli.parse`, `cli.help`, `cli.render_error`, `cli.complete`):

- **Conventions:** Primary target/prompt positional; all modifiers/scopes/pagination as `--flags`; universal `--json`; stdout strictly data, stderr strictly diagnostics; auto-assigned IDs with optional `--id`; exit codes `0` ok, `1` failure, `2` usage/unavailable, `3` refused/question, `4` connection lost, `5` cancelled, `6` interrupted, `124` timeout.
- **`VIZ_THREAD` caller identity:** Automatically injected into every ACP worker env, parsed once at `app/main.blood` into `Option<Thread>`:
  - `viz run` / `viz thread create`: auto-defaults `--parent` to `VIZ_THREAD` and inherits its project (override with `--parent`, `--project`, or `--root`).
  - Read-only `viz show` / `viz thread show`: defaults `THREAD` to `VIZ_THREAD` when omitted.
  - Mutating/destructive commands (`send`, `stop`, `delete`, `archive`, `move`, `rename`): always require explicit `THREAD`.
  - Future 2g reactive wakeups (`--notify`, `viz watch`): automatically target `VIZ_THREAD`.
- **Core commands:** `server run|logs|validate`, `run`, `send`, `stop`, `show`, `search`, `list`, `project`, `thread`, `models`, `usage`, `queue`, `questions`, `answer`, `tasks`, `blob`, `git`, `worktree`, `timer`, `bot`, `watch`, `wait`, `message`, `completions`.

---

## 4. Execution Roadmap

### Completed
- [x] **Phase 0 (0a–0b):** Clean headless build root, package boundaries, `viz` naming.
- [x] **Phase 1 (1a–1d):** Core retry/dedup story, deterministic Lab loop & replay, durable Unix socket + SQLite store, standalone `pkg/acp` over real pipes.
- [x] **Phase 2a:** Projects, lead identities, threads, hierarchy, archive/restore, safe preview-confirmed deletion, transcript paging & search.
- [x] **Stdlib & Architecture Pass:** `@derive(cli.Command)` flag-driven CLI with auto-assigned IDs, `@derive(bind.Pack)` wire codec, `pkg/config` (`@derive(config.Config)`), `std.json.Framer`, `std.time`, `std.path`, persistent `sql.sqlite.Open` layer, zero-clone `DeliveryPlan`, `verify.Model`/`Sut`/`ReachTracker`/`breaks`.
- [x] **F1 · Relational `STRICT` SQLite schema & FTS5:** Zero JSON blobs in SQLite, `STRICT` tables (`head`, `projects`, `threads`, `sessions`, `receipts`, `deliveries`, `entries`), partial/FK constraints, `sql.migrate`, external-content FTS5 search.
- [x] **F2 · Domain Newtypes, `cli.Value` & `VIZ_THREAD`:** `StoreId`, `SessionId`, `Revision`, `EntryPos`, `Cursor`, `Timestamp`, `PeerId`, `WireVersion`, `Option<Thread>` parents, `cli.Value` operand parsers, and `VIZ_THREAD` worker injection + safe CLI defaults.
- [x] **Phase 2b:** Dual-version ACP v1/v2 auto-negotiation & dynamic `configOptions`, multi-harness config/presets, `ProbeGen`-fenced discovery, mid-turn model/effort selection, bounded warm-session LRU/TTI (`pkg/cache`), structured context handoff & `SessionLost` recovery, exact `pkg/decimal` tree cost totals, subscription quota/pace tracking (`std.Redacted`), and `viz harnesses`/`models`/`usage`/`thread set`.
- [x] **Phase 2c:** Server-owned steering & queueing (`--queue`, `viz queue list/take/promote`, `viz stop --tree`), durable `STRICT` SQLite `questions` + `question_choices` + `question_answer_fields`, live ACP deferred permissions/forms/URL questions (`viz questions`, `viz answer`, exit `3` on pending question) with client `AnswerTracker`, background tools/terminals/notices/commands with session provenance & independent cancellation (`viz tasks --cancel`), and slash-input resolution (`resolve_slash_input`, `--command`).
- [x] **Phase 2d:** Content-addressed blob store (`BlobDigest`, `BlobRef`, `AttachmentSlot`, `BlobLimits`, `BlobError`) unified in `viz.contract` and wire protocol v8 (`PutBlob`, `GetBlob`, `CleanupBlobs`, `SendAttached`, `QueueAttached`), durable `STRICT` SQLite v8 (`blobs`, `attachment_refs`, `receipt_attachments`) with GC retention across active turns/queue/recovered/persisted entries & restart, ordered mixed attachments + ACP image block delivery with fallback notices, client/connection helpers, and `--attach` on `viz run`/`viz send` plus `viz blob get|gc`.
- [x] **Phase 2e:** Read-only Git inspection via Blood's `git`/`diff`/`walk` packages (`status`, `branches`, `files`, unified diffs across staged/unstaged/working-tree/commit/branch-range/turn-snapshot), pure `ReviewSession` `ReviewGen` fencing & per-turn authorship classification, line quoting (`quote_changed_lines`, `quote_file_lines`), safe linked worktree lifecycle (`create_worktree` with disabled repo hooks & viz-only setup + timeout/cleanup, stash-free & index-preserving `copy_uncommitted_work` with atomic conflict refusal, `preview_worktree_removal` & guarded `remove_worktree`), wired end-to-end into `viz git`, `viz worktree`, `viz run --worktree [--branch]`, and isolated temp-repo `@tag("process")` tests.
- [x] **Phase 2f:** One-shot reminders and named repeating 5-field cron schedules (`TimerId`, `ScheduleName`, `TimerKind`, `TimerInfo`, `TimerScope`) wired end-to-end across contract, transport v7, pure server, durable `STRICT` SQLite v7 (`timers` + `timer_firings` `OccurrenceKey` deduplication + partial unique repeating-name index), TZif-backed runtime tick loop (`serve.blood`), pure client, and `viz timer add|set|list|cancel` CLI.
- [x] **Phase 2g:** Project leads (`threads_one_lead` protection), persistent bots (`CreateBot`, `SetInstructions`), restart-durable `Pause`/`Resume` (suppressing automatic timers and wakeups), `Wipe` (`wipe_gen` + `context_since` boundary with warm ACP session eviction while FTS5 search preserves pre-wipe history), attributed inter-thread `RelayMessage`, durable coalesced `WakeupKey`-deduplicated reactive parent & `--all`/`--any` watch subscriptions across contract/transport v9, pure server, `STRICT` SQLite v9 (`watches`, `watch_targets`, `wakeup_deliveries`), pure client, and `viz bot|watch|wait|message` CLI.
- [x] **Phase 2h:** Discord v10 connector wired end-to-end over standalone `pkg/discord` (`caps: []`) and Blood's `http` + `tls` packages behind `service DiscordTransport` (`LiveDiscordTransport` in production, `LocalDiscordTransport` layer in tests with zero production test flags), 1:1 unique bot↔`DiscordProfile` binding enforced in pure server rules (`verify.Model`/`breaks`) and `STRICT` SQLite (`threads_one_discord_profile`), wire v11 `Request.Connectors`/`Response.Connectors`, `DiscordDriver` live config reload/secret revocation + authorized inbound routing (neutralized quotes, pause-aware) + chunked secret-scrubbed outbound replies in `serve.blood`, and `viz bot create/set --discord` + `viz server connectors` CLI.
- [x] **Phase 2i:** Multi-machine SSH federation wired end-to-end over `viz server stdio`, configurable `machine_id` with collision validation in `config.toml` + `load_configured_machines`, unified linear `PeerLink` (`Unix` | `Ssh`) with bounded timeouts and clean `defer` process teardown, global `--machine <name>` routing across all server-backed CLI commands (with `VIZ_THREAD` remote collision safety and exit-2/exit-4 no-fallback diagnostics), `viz machines [--json]`, federated `--all-machines` on `viz list`/`viz search`/`viz project list` backed by `viz.client.FederatedClient` (hiding offline peers and reporting `missed_machines`), and isolated real-process two-server SSH partition/reconnect tests (`tools/lab/host_stdio_tests.blood`).
- [x] **Phase 2j:** Cross-machine thread move & durable adoption wired end-to-end across lifted `viz.contract` transfer types, `TransferCoordinator` embedded in pure `State` with single-owner freeze invariants (refusing mutations and timer firing while in-flight), `STRICT` SQLite `transfers`/`transfer_items`/`forwarding` persistence & restart hydration, SHA-256 `BlobDigest`-verified tar bundles carrying self-contained `repo.bundle` + dirty/deleted work + timers + transcript entries, wire protocol v12 (`TransferStatus`/`TransferPrepare`/`TransferAdopt`/`TransferArchiveSource`/`TransferAbort`), fresh destination ACP session handoff (`HandoffReason.MachineTransfer`), `viz thread move --to <MACHINE> [--transfer-id] [--project] [--dest-dir] [--abort]`, forwarding display in `viz thread show`, and isolated two-server `@tag("process")` recovery tests (`tools/lab/host_transfer_tests.blood`).
- [x] **Phase 2k:** Live configuration validation & atomic swap-on-valid reload (`ConfigReloader` + `ServerOps` poll loop preserving active config on bad reload), structured offline-readable per-thread/server JSONL diagnostic logs (`ThreadLogStore` via `log` + `std.Log`, omitting prompts/answers/secrets by construction), standalone `pkg/systemd` readiness/watchdog/live socket-activation bridge (`Listener.from_activated_fd` + `Runtime.open(..., activated_fd)` preserving activated socket paths on close), linear-type + lexical-scope zero-leak graceful shutdown, offline `viz server logs` & `viz server validate` CLI commands, offline `--help` & `completions`, Nix/Home Manager support, and isolated real-process operational tests (`tools/lab/host_ops_tests.blood`).

### Phase 2 · Remaining Headless Server, Client & CLI

Ship each row as small verified commits (failing case → pure decision → adapter → client projection → CLI → isolated process test) guided by architectural judgment and invariant proofs.

| Row | Deliverable | Stdlib / Packages to Use | Required Demonstration |
| --- | --- | --- | --- |
| ~~**2c**~~ *(done)* | **Steer by default, queue on request** (server-owned), edit/promote queued prompts, stop a tree, background tools/notices/commands, permissions, forms & URL questions | `pkg/acp`, `std.url`, `pty`/`vt` (when terminal tools arrive) | Run the 4 steering/queueing sequences below; race cancel against output/end/restart; race two clients answering; confirm late receipt for A never unlocks B. |
| ~~**2d**~~ *(done)* | Files, mentions, ordered attachments, image ingestion & fallback, content-addressed blob store (`BlobRef { digest, size, mime }`), limits, retention & cleanup | `image`, `std.mime`, `walk`, `std.enc`, `std.hash` | Delete source after ingestion, fetch saved image, reject oversized input, retain referenced blobs across cleanup & restart. |
| ~~**2e**~~ *(done)* | Git status, branches, files, diffs by thread/tool/turn/branch/commit/working tree, worktree create/setup/copy/remove | `git`, `diff`, `walk`, `std.path`, `std.sys.Process` (write ops) | Real temp repos with staged/unstaged edits; interrupt setup; copy dirty work without touching index/stash; refuse unsafe removal; discard stale diffs. |
| ~~**2f**~~ *(done)* | One-shot reminders, named repeating schedules, replacement, cancellation, time zones, restart & missed deadlines | `schedule`, `time`, `std.time` | Jump wall time both ways, cross DST transition, race cancellation against firing; no occurrence enqueues twice. |
| ~~**2g**~~ *(done)* | Bots & project leads (own folders/instructions), pause/resume, wipe, delegated children, inter-thread messages, **durable reactive parent/watch wakeups (`viz watch --all\|--any`)** & blocking `viz wait` | Reuse 2a/2b/2f + SQLite `subscriptions` | Restart while paused; wake only responsible parent once (coalesced); preserve searchable history through wipe; no duplicate wakeups. |
| ~~**2h**~~ *(done)* | Discord connector via standalone `pkg/discord`: lifecycle, access rules, bot identity, inbound/outbound messages, replies, reads, reactions, files & redaction | `pkg/discord`, `http`, `tls`, `ratelimit`, `std.url`, `std.mime`, `std.Redacted` | Local gateway+REST double; replay duplicates/delays/429s/disconnects; check permissions, untrusted quoted history, secret removal; live sends opt-in. |
| ~~**2i**~~ *(done)* | Independent servers over SSH, composite `(Machine, LocalId)` client state, remote commands/catalogues/files/search/history/timers/agents/bots & cross-machine children | `viz.transport` over SSH `std.sys.Process`, `std.tasks` | Two temporary servers over isolated SSH; partition one (local continues, offline threads hide, search reports missed machine, remote IDs never collide with local); catch up on return. |
| ~~**2j**~~ *(done)* | Cross-machine move & adoption: repo transfer, local commits, dirty work, timers, source archive & destination session | `git`, `tar`/`zip`, `walk`, `std.Uuid` | Break every transfer step including lost confirmation; retry by transfer ID; single owner; never archive source before durable adoption. |
| ~~**2k**~~ *(done)* | Config validation & live reload, structured offline-readable logs by thread number (no prompts/answers), service activation, graceful shutdown, CLI help & offline completions, Nix & Home Manager | `cli`, `log` + `std.Log`, `config`, `pkg/systemd` | Packaged binary with private paths; bad reload preserves active config; concurrent starts; signal shutdown with zero leaked children/locks/subscriptions; offline logs & completions. |

#### 2c Steering & Queueing Contract

The server decides steer vs queue (clients never simulate queueing with local timers):
- **Send while idle** → start immediately. **Send while working** → steer active turn (if agent lacks steering, explain fallback and keep in visible queue without interrupting).
- **Queue while working** → visible waiting prompt; starts separate turn in acceptance order after completion (even for identical text or after sender leaves).
- **Edit / take back / promote ("Send now")** → preserve attachment positions and current draft; stale selection cannot promote its neighbour. **Stop** halts automatic dispatch and returns unsent prompts grouped by thread, surviving requester disconnect and restart.
- *Owner review item for 2c:* with steering unavailable, keep "Send now" from cancelling an active turn and offer explicit "Stop and send".

Four deterministic sequences required in 2c: (1) *Correct now, follow up later*, (2) *Finish during steering*, (3) *Race two clients (takeback vs promote + lost reply)*, (4) *Stop during a stream + restart*.

---

## 5. Phase 3 · Headless Acceptance & Testing Contract

**No TUI or desktop code before Phase 3 passes.**

- **Testing ladder:**
  1. Plain Blood unit tests for local rules and newtype parsing.
  2. `verify.Model` + `verify.Spec.explore`/`conform` + `verify.ReachTracker` + `verify.breaks` for stateful/concurrent invariants (server admission, queue/steering, client reconciliation, wakeups).
  3. Seeded simulation & typed replay in `tools/lab` (`just replay FILE`) sharing production transitions and virtual time/faults (`std.sim` where adapters use services).
  4. Real isolated boundaries (`sql.sqlite.Open`, Unix sockets, ACP v1/v2 subprocess pipes, temp Git repos, isolated SSH) in `tools/process-tests.py`.
- **Deliverables:**
  - [ ] **3a · Cross-feature recovery:** Project lead delegates remote child in worktree with attachment; disconnect, child asks question, second client answers with lost ack + retry, finishes, wakes lead once; restart both servers and verify. Second scenario with timer, paused bot, and local Discord double.
  - [ ] **3b · Isolation, report & speed:** Local workflow report linking stories to owning symbols, reach, timings, and replay commands; verify clean checkout runs focused rule (`<1s` warm p95), `just test changed` (`<10s`), `just gate` (`<30s`), and `nix build`.
  - [ ] **3c · Owner walkthrough:** Live CLI exercise, capability report, review steering/queue defaults and initial TUI scope.

---

## 6. Phases 4–6 · TUI MVP, Desktop MVP & Backlog

- **Phase 4 · TUI MVP (`src/tui`, using `tui`/`terminal`/`md`/`syntax`):** Fresh package consuming only `viz.client` and `viz.connection`. Local single-project MVP: start thread, edit/paste/send, stream, steer/queue, stop, switch threads, disconnect/recover. Review rows **T0–T4** one at a time with explicit owner sign-off (`just lab tui`, private review bundles under `target/lab/`).
- **Phase 5 · Desktop MVP (`src/desktop`, using `ui`/`ui.app`/`ui.desktop`/`ui.tokens`/`motion`):** Starts only after T4 acceptance. Native desktop presentation over the same client library and behavior; review rows **D0–D4** individually (`just lab desktop`). Share semantic control contracts across surfaces, never a cross-platform widget language.
- **Phase 6 · Backlog (owner-chosen, TUI first then Desktop):** (1) Questions & forms, (2) Queue editing / tree cancel / attachments / tools, (3) Search / projects / remotes / models, (4) Git review / diff quoting / markdown / images / terminal panes, (5) Leads / bots / connectors / schedules / quotas. Measure CPU/render budgets separately (`@budget`, `<50ms` p95 input feedback, 10k-message responsiveness).

---

## 7. Installation (Separate Owner-Directed Event)

Completing milestones never installs viz or resets user state. At install time: back up existing state, stop active services, initialize a fresh store in the configured XDG paths, refuse unexpected database formats with an actionable error (never wipe automatically), and verify activation, restart, and reconnect.
