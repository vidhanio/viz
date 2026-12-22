# `viz` Plan (Finalized Redesign — Radical Simplicity)

> `viz` is my personal coding workspace.
>
> A thread is a conversation in a directory. It can run through different ACP harnesses and models over its lifetime.
>
> A bot is a thread with a permanent home directory (`SOUL.md`, `MEMORY.md`), optional Discord DM bridge, and timers.
>
> A subagent is a thread with a parent.
>
> Each computer owns its conversations in SQLite. Clients connect directly to computers over Unix sockets or Tailscale (`whois`-admitted).
>
> SQLite remembers conversations. Git remembers worktrees. Harnesses manage sessions. Clients render current state.
>
> If something interrupts execution, show me what happened and let me continue.

---

## 0. Rules, Locked Decisions & Agent Stack

**Preserved from earlier waves:**
- Strict XDG/Nix split: read-only `$XDG_CONFIG_HOME/viz` (`ConfigRoot`, `Secret::{File, Env}` only) and writable `$XDG_STATE_HOME/viz` (`StateRoot`).
- Direct tailnet transport: `Endpoint::{Local, Unix, Tailnet}` with mutual host `tailscaled` `whois` admission (`viz-rpc/src/tailnet.rs`).
- Agents & bots talk to `viz` **only via the `viz` CLI** (bash) over the `0600` socket — no MCP bridge, no HMAC segment tokens. The server injects `VIZ_THREAD` (and `VIZ_CONFIG` when explicit) into each harness process and sends each new ACP session a slim `viz` system prompt (over ACP `systemPrompt` when supported, else prepended to the first prompt).

**Locked product decisions (2026-12-20):**
- **No Git status/diff review:** No `git.status`/`git.diff` RPCs, no `viz repo status|diff`, no changes/diff inspector in any client, no `worktrees.rs` status preflight (non-forced `git worktree remove` already refuses dirty/untracked worktrees atomically). Git is ONLY: main repo-root grouping, managed worktrees (create/remove/orphan sweep/fork), branch/worktree listing, and best-effort bot-home auto-commit. ACP tool-call edit diffs in the transcript stay.
- **No queueing — `thread.send` always steers:** Queueing is removed completely (no `queued` turn status, no `turns_queue` index, no `thread.cancel_queued` RPC, no `queued_turns`, no Queue strip or Queue context section). Sending to an idle thread starts a turn; sending to a busy thread **steers** it (native active steer when a harness supports it; otherwise **tool-safe cancel-and-reprompt** on the same live ACP session via `Execution::Steering`: never aborts an active tool call mid-flight — waits until all open tool calls complete, then cancels at the safe boundary and immediately submits the steer from a single in-memory pending steer slot. Explicit `thread.stop` still hard-cancels immediately).
- **No permission or access-mode system:** Harnesses always run full-access (`viz-acp` selects a native full-access mode when advertised — `full-access`, `agent-full-access`, `bypassPermissions`, `yolo`, `full` — and answers any `session/request_permission` with allow-once). No `AccessMode`, no `threads.access`, no `--access`, no read-only toggle, no permission UI. *(ACP elicitation `Form` questions remain.)*
- **Upfront in-memory Harness Catalog & strict validation:** Probe configured harnesses on server start, store capabilities/models/thinking/options/commands in memory, and strictly validate every `thread.launch`, `thread.update`, `thread.fork`, `agent.spawn`, bot config, and turn claim against the catalog. If a live session rejects a requested setting, fail the turn loudly — never warn-and-continue on the wrong model.
- **Extract `viz-app` above `viz-client`:** CLI stays lean on `viz-client`; `viz-tui` and `viz-desktop` share UI-neutral state, projections, drafts, actions, highlighting, themes, and fixtures in `viz-app`.
- **Scrap `viz-tui` and rebuild from scratch** (OpenCode TUI-inspired, no LOC budget) + **direct Rune `viz-desktop`** pinned to exact Rune `32c1408906` (OpenCode Dev-inspired, vendored `Inter` + `OpenMono`, split Nix outputs `packages.viz` and `packages.viz-desktop`).
- **No bot-file or reminder editing UI:** Bots manage `SOUL.md`/`MEMORY.md` and timers themselves; users open bot files in their own editor. UIs show read-only bot status/next timer (Desktop keeps an "Open folder" reveal button on bot threads). Arbitrary `thread.move` stays CLI-only.
- **No `anomalyco/tear`; replace `echo_acp.py` with dev-only Rust `viz-mock-acp`:** Standard Rust testing only — synchronous colocated pure unit tests (`#[cfg(test)]` / `tests.rs`), `proptest`, integration & black-box E2E driven by a schema-typed Rust mock ACP binary (`viz-mock-acp` alongside `viz-testkit`, using `agent-client-protocol-schema`), TUI `TestBackend` + `insta` scenes + focused PTY smoke tests, and Rune headless runtime + `--snap`.
- **Fresh squashed SQLite schema:** Keep one clean `0001_schema.sql` (without `threads.access`) through the redesign, with `.sqlx/` offline metadata (`SQLX_OFFLINE=true`).

**Accepted on purpose (DO NOT build tables, triggers, or state machines to "fix" these):**
- A crash mid-turn marks the turn `interrupted`; the user retries.
- Pending ACP elicitation forms live in memory and vanish on daemon restart alongside the harness.
- A Discord reply can be lost if the daemon dies between turn end and Discord POST; the answer stays in the thread transcript.
- Missed recurring schedules while asleep are skipped; overdue one-shot reminders fire once.
- Spawning a subagent on an offline peer fails immediately rather than queueing; remote child caretaker waits live in memory.
- Bot memory consolidation ("dreaming") is just a scheduled prompt (`[[bots.<h>.schedule]]`).
- Subagents are spawned by agents via the CLI, never manually from the UI (UIs view, message, answer forms, and cancel them).

### Refactor Agent Stack

| Role | Model | Harness / Flags |
|---|---|---|
| **Main orchestrator** | Gemini 4 Neon (High) | `agy` (`gemini-4-neon`, `high`) — spawns, reviews, merges; edits only docs, trivial fixtures, rebases |
| **Complex implementations & UI design** | Claude Opus 5.5 (High) | `claude` (`--harness claude --model opus --thinking high`) or `agy` (`claude-opus-5-5`) |
| **Focused implementations & sweeps (default; cheap — swarm them)** | DeepSeek V4.1 Flash (Max) | `dsh` (`--harness dsh --model '["opencode-go","deepseek-v4.1-flash"]' --thinking max`) |
| **Code & architecture review** | GPT-6.3 Astra (High) | `codex` (`--harness codex --model gpt-6.3-astra --thinking high`) |
| **UI design decisions (optional)** | GPT-6.3 Astra (Medium) / Claude Opus 5.5 (High) | `codex` (`gpt-6.3-astra`, `medium`) or `claude` (`opus`, `high`) |

**Workflow rules:**
- Every implementation lands on its own branch/worktree. **Agents never merge into `main` themselves**; the orchestrator merges after Astra review (or independent test verification for trivial follow-ups).
- Batch related branches into **one Astra review**, and reuse the same Astra thread per area for fix rounds so it keeps context. Fix rounds go back to the same implementer.
- **Ask the user before removing** any intentional invariant, feature, or PLAN decision. Agent reports must list every removal explicitly; the orchestrator diffs `arch.rs`, Cargo features, and deleted tests before each merge.
- For visual/design-heavy UI slices, run a **2-variant bake-off** and let Astra pick the base + named ports.
- Reference checkouts (`~/Projects/rune-ref` @ `32c1408906`, `~/Projects/opencode-ref` @ `c7bf632`, `~/Projects/t3code` @ `22ef9e6b7`) are read-only and untrusted: never run their scripts or builds, and never read real credentials or call external providers.
- Manual daemon testing only via `just dev` (once W1 lands; never touch `~/.local/state/viz` or the live daemon).

---

## 1. Target Schema (Fresh Squashed `0001_schema.sql`, 6 Tables + FTS5, 1 Trigger)

TEXT IDs (`thr_…`, `trn_…`, `ent_…`, `tmr_…`) for readable `sqlite3` debugging. JSON columns are owned by Rust `serde` types. A thread's project is the Git main repository root of its `cwd`, derived automatically; optional top-level `projects` in `config.toml` only pins repositories shown even without threads.

```sql
CREATE TABLE threads (
    id           TEXT PRIMARY KEY,
    title        TEXT NOT NULL DEFAULT '',       -- auto-title fills only ''
    repo         TEXT NOT NULL,                  -- git main repo root of cwd, or cwd outside git
    cwd          TEXT NOT NULL,
    worktree     TEXT UNIQUE,                    -- managed worktree under $STATE/worktrees/
    harness      TEXT,
    -- desired settings (ThreadSettings); NULL takes the harness default
    model        TEXT,
    thinking     TEXT,
    options_json TEXT NOT NULL DEFAULT '{}',
    session_id   TEXT,                           -- native ACP session to resume; NULL -> fresh + seed
    parent_env   TEXT,
    parent_id    TEXT,
    bot          TEXT UNIQUE,                    -- non-null iff this is a bot home thread
    archived     INTEGER NOT NULL DEFAULT 0,
    unread       INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL
) STRICT;
CREATE INDEX threads_repo ON threads(repo);

CREATE TABLE turns (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    status      TEXT NOT NULL CHECK (status IN
                    ('running','completed','failed','cancelled','interrupted')),
    prompt_json TEXT NOT NULL,                   -- { text, attachments: [digest] }
    origin      TEXT NOT NULL DEFAULT 'user',    -- user | agent | discord | timer
    reply_to    TEXT,                            -- Discord channel id if replying to a DM
    error       TEXT,
    usage_json  TEXT,
    created_at  INTEGER NOT NULL,
    ended_at    INTEGER
) STRICT;
CREATE UNIQUE INDEX turns_one_running ON turns(thread_id) WHERE status = 'running';
CREATE INDEX turns_thread ON turns(thread_id, seq);

CREATE TABLE entries (
    seq        INTEGER PRIMARY KEY AUTOINCREMENT,
    id         TEXT NOT NULL UNIQUE,             -- adapter-minted EntryId
    thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    turn_id    TEXT REFERENCES turns(id) ON DELETE SET NULL,
    data_json  TEXT NOT NULL,
    created_at INTEGER NOT NULL
) STRICT;
CREATE INDEX entries_thread ON entries(thread_id, seq);
CREATE INDEX entries_turn ON entries(turn_id);

CREATE VIRTUAL TABLE entries_fts USING fts5(text, content='', contentless_delete=1);
CREATE TRIGGER entries_fts_delete AFTER DELETE ON entries BEGIN
    DELETE FROM entries_fts WHERE rowid = old.seq;
END;

CREATE TABLE attachments (
    thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    digest     TEXT NOT NULL,
    mime       TEXT NOT NULL,
    name       TEXT NOT NULL,
    data       BLOB NOT NULL,
    PRIMARY KEY (thread_id, digest)
) STRICT;

CREATE TABLE timers (
    id          TEXT PRIMARY KEY,
    bot         TEXT NOT NULL,
    due_at      INTEGER NOT NULL,
    recurrence  TEXT,                            -- cron expr; NULL = one-shot reminder
    prompt      TEXT NOT NULL,
    reply_to    TEXT
) STRICT;
CREATE INDEX timers_due ON timers(due_at);

CREATE TABLE children (
    parent_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    env         TEXT NOT NULL,
    child_id    TEXT NOT NULL,
    dedup_key   TEXT,                            -- `viz agent spawn --key`
    title       TEXT NOT NULL,
    created_at  INTEGER NOT NULL,
    PRIMARY KEY (parent_id, env, child_id),
    UNIQUE (parent_id, dedup_key)
) STRICT;
```

---

## 2. Modular Architecture Across Layers

### 2.1 Wire & Transport (`viz-protocol`, `viz-rpc`)
- Single framing everywhere: `[u32 big-endian len][UTF-8 JSON]` (`tokio-util` `LengthDelimitedCodec`). Keep `viz-rpc/src/tailnet.rs` mutual `whois` admission and add an in-process duplex transport for tests.
- **Typed RPCs:** Small declarative `macro_rules!` in `viz-protocol` defining `Method` (`type Output`) and `Client::call::<M>(params) -> Result<M::Output>`, eliminating all `let Response::X(..) = r else { unexpected }` downcasts and duplicated `unexpected` helpers. Keep plain `{method, ...}` JSON and exhaustive server `match` dispatch across `viz-server/src/api/*.rs`.
- **Single negotiated connection constructor** in `viz-rpc` shared by CLI, `viz-client`, and peer federation. `Hello` carries `protocol_version`, canonical `environment`, and an ephemeral `server_instance_id` UUID (so clients immediately detect daemon restarts).
- **Clean subscription & sync contract:**
  - `ThreadSubscribe` returns `ThreadBaseline { subscription_id, revision, detail, entries, turns, overlay, older }` with any in-flight `StreamPrefix` **inlined** (no separate prefix delivery or channel-drain race).
  - Events carry `(subscription_id, revision)`: wrong ID or old revision → ignore; gap → resubscribe that thread independently.
  - Targeted workspace events (`ThreadSummaryUpserted`, `ThreadRemoved`, `HarnessesChanged`, `SubscriptionsChanged`) replace coarse `ThreadsChanged` full-snapshot storms (`WorkspaceInvalidated` kept only as lag/bulk fallback).
  - Client-generated `turn_id` on `ThreadSend` deduplicated transactionally by `(thread_id, turn_id)` so explicit retry after a dropped connection never duplicates a turn (zero new tables).
  - First-class `EntryData::Plan { entries: Vec<PlanEntry> }` upserted per turn (replaces lossy stringified plan tool calls).
  - Separate `HarnessPresence::{Closed, Opening, Ready}` on `ThreadDetail` and `Event::ThreadLive`.

### 2.2 Backend (`viz-server`, `viz-acp`, `viz-git`)
- **Decompose god-files** (delete `multiple_inherent_impl = "warn"` from `Cargo.toml`; enforce ~800-LOC soft / 1,200-LOC hard file-size ratchet):
  - `viz-server/src/store/` split per table (`mod`, `threads`, `turns`, `entries`, `attachments`, `timers`, `children`, `search`); fix `fetch_turns_for` so entryless failed/interrupted turns are always returned in sequence order.
  - `viz-server/src/threads/` (`registry`, `launch`, `actor`, `execution`, `stream`, `waiters`, `idle`, `events`) with one typed **`Execution`** enum (`Cold | Opening | Configuring | Running | Cancelling | Steering | Warm | Halted`) where `ActiveTurn` owns immutable claim-time `ResolvedSettings`, pending elicitation forms, and streaming buffer, and `thread.send` while busy steers immediately (no turn queue).
  - `viz-server/src/api/` split per domain (`thread`, `agent`, `bot`, `catalog`, `worktree`, `file`, `search`, `usage`).
  - `viz-server/src/bots/` subscribes to `ThreadBus` (`TurnStarted`, `TurnEnded`, `ChildFinished`) for Discord typing, replies, home commits, and subagent wakeups (`Actor` never holds `Bots` or `TypingGuard`); fix `bots/discord.rs` gateway reconnect with `backon` and test pure chunking/`NO_REPLY` logic directly.
- **Generation-safe idle harness budget:** `[server] idle_timeout_secs = 300`, `max_idle_harnesses = 4` (`0` = release immediately), plus optional per-harness `[server.harnesses.<id>] idle_timeout_secs` override (e.g., `3600` for harnesses with 1-hour prompt caching). Shared synchronous `IdleBudget` deque keyed by `(ThreadId, SessionGeneration)` with RAII `IdleRegistration::drop`. Idle `thread.stop` and `archive` release immediately; daemon shutdown awaits tracked ACP process-group teardown.
- **Upfront Startup Harness Catalog (`viz-server/src/catalog/`, `viz-acp/src/probe.rs`):**
  - In-memory `HarnessCatalog` probed concurrently on server start (concurrency 2, isolated `$STATE/probe/<id>/` cwd, same env/secrets, `mcpServers: []`, no prompts).
  - Short boot grace window (3–5s) before signaling ready; slow harnesses finish in the background and push `Event::HarnessesChanged`.
  - Explicit `ProbeState::{Probing, Ready, Stale, NeedsAuth, Unavailable}` and `Knowledge<T>::{Known(T), Unknown, Unsupported}`.
  - Startup probe captures model list, default model's thinking levels, options, capabilities, and advisory commands (waiting 2–5s for late `config_option_update`/`available_commands_update`), calls `session/delete` if advertised, and reaps the process group.
  - **Lazy + targeted per-model thinking discovery:** passively cache `model -> thinking_choices` from live sessions; when a request names a non-default model + explicit thinking whose domain is `Unknown`, run one bounded single-flight targeted probe (setting the model, reading options, **and always restoring the original model on every exit path**). Foreground thread opens preempt/seed background probes.
  - Requests arriving while `Probing` await the harness's `watch` channel up to a bounded cap (5–15s), then fail with retryable `HarnessDiscovering`/`Unavailable`. Manual `catalog.refresh` (`viz harness refresh`) re-probes single-flight.
  - **Single admission choke point:** `HarnessCatalog::resolve(harness, desired, defaults) -> Result<ResolvedSettings, SettingsError>` (private-field token, structured errors with `offered` choices) enforced on `thread.launch`, `thread.update`, `thread.fork`, `agent.spawn`, bot startup, and turn claim. Invalid requests create zero DB rows, worktrees, or sessions.
  - **Loud execution-time reconciliation:** `viz-acp` applies model first, re-reads options, confirms thinking & custom options, and **fails the turn loudly** (invalidating the catalog entry) if anything is rejected or unconfirmed.
- **Slim `viz-git`:** Keep only `main_root`, `branches`, `worktrees`, `create_worktree`, `remove_worktree`, and bot-home `init`/`commit_all`. Delete `changes.rs`, `files.rs`, unused `history.rs` APIs, and `worktrees.rs` status preflight.

### 2.3 Shared Client & Application Seam (`viz-client`, `viz-app`)
- **`viz-client`** (used by CLI, `viz-app`, peers — zero UI-toolkit deps): negotiated `WorkspaceClient`, multi-env `FleetClient`/`FleetState` across all `ClientConfig::endpoints()` with per-env `workspace_rev` and per-thread `thread_rev` stamps, decoupled RPC awaits, independent per-thread resubscribe on reconnect. Refactor `viz` CLI (`context.rs`, `completers.rs`) onto `viz-client`.
- **`viz-app`** (used by `viz-tui` and `viz-desktop` — zero Ratatui/Rune deps):
  - `WorkspaceTree` (`Env → Repo → Thread → recursive Subagents` + `Bots`, pinned repos, cross-env `@peer` badges, cycle/orphan safety, attention rollups).
  - `ThreadContext` (right Context Panel projection: live `Plan` checklist, Subagents, Context/Cost meter, Session settings + `HarnessPresence`, read-only Bot status/next timer).
  - `TimelineModel` (merges entryless failed/interrupted turns, `StreamOverlay`, structured `ToolView`, `similar` ACP edit diff hunks, `PlanCard`, `SubagentLink`).
  - `Tabs`, serialized `(EnvId, ThreadId)` `Drafts` (revision-checked clear-on-ack; clean per-tab drafts without multi-draft concatenation), `Action` vocabulary, exact 5 local slash commands (`/new`, `/model`, `/thinking`, `/attach`, `/detach`), `@` completion, `highlight` (`rune-highlights`), base16 `Roles`, `Brand::svg -> &'static str`, and deterministic `fixture` builders.

### 2.4 Frontends (`viz-tui` & `viz-desktop`)
- **`viz-tui` (rebuilt from scratch, OpenCode-inspired):**
  - Pure TEA (`App::reduce(&mut App, Msg, &FleetState) -> Vec<Effect>`, zero I/O in `reduce`/`view`).
  - Single static `keymap::ACTIONS` table driving dispatch, `Ctrl+P` fuzzy Command Palette (`nucleo-matcher` + thread-ID lookup), and `F1` searchable Keybindings overlay.
  - One reusable `SelectDialog<T>` (from OpenCode `cli-rs`) for every picker + bounded `DialogStack` trapping focus & mouse.
  - Responsive layout: top tab strip + bottom status line; **≥168 cols** docks both left sidebar and right Context Panel (preserving ≥80–100 cols for chat); **110–167 cols** docks left sidebar with `Ctrl+]` Context Panel toggle (auto-hiding left below 140 cols); **<110 cols** modal drawers.
  - Non-modal `tui-textarea-2` composer (chords routed via `keymap.rs`) + `Ctrl+G` `$VISUAL`/`$EDITOR`; RAII `TerminalGuard` with Kitty `DISAMBIGUATE_ESCAPE_CODES` for `Shift+Enter`; standard `ratatui::Terminal<CrosstermBackend>`; from-scratch `pulldown-cmark` GFM + table engine + `rune-highlights`; `ratatui-image` 13 + `resvg` (halfblock/glyph fallback under `$TMUX`/`$ZELLIJ`).
  - Zero stubs: full core coding/thread management parity (threads, tabs, subagents, forms, search, usage, catalog pickers, steering on send, worktrees/fork, archive/rename/unread/delete, attachments, read-only bot status). No queue UI, no bot-file editing, no reminder CRUD, no thread-move UI.
- **`viz-desktop` (direct Rune `32c1408906`, OpenCode Dev-inspired):**
  - Exact Rune pin `32c1408906`; `rune-kit-core` features `["shell-layout", "syntax", "markdown", "code-editor", "ansi-log", "menu"]`; `[profile.dev.package."*"] opt-level = 2`.
  - Vendored `Inter` + `OpenMono` fonts; flat layers, 1px hairlines, 13/16 UI + 14/22.4 prose, 28pt controls, 696pt reading lane, 16/20/32 timeline rhythm, painted strictly from base16 `Roles`.
  - Composed `Desktop` sub-states over `viz-app` + `FleetClient` + idempotent `AppSpec::poll` + Rune waker (no kernel/plugin host/shadow store).
  - `WindowTitlebar` + `TabStrip`; left `Sidebar` (`WorkspaceTree` + Usage footer popover); virtualized `timeline` + ACP edit `DiffView` inside tool cards; `composer` (catalog-validated `Combobox` pickers, `@`/`/`, `Tx::open_files`); Elicitation Form modal + `Cmd/Ctrl+P` Command Palette; right `SplitView` Context Panel (plus simple "Open folder" on bot threads; no bot/reminder editing UI).
  - Split Nix outputs: `packages.viz` (headless server + CLI + TUI, zero GUI closure) and `packages.viz-desktop` (GUI binary + `.desktop` entry + icon + rpath).

### 2.5 Dev Ergonomics & Testing
- **Safe-by-construction debug isolation:** Under `#[cfg(debug_assertions)]`, when no explicit `--config` is given and neither `VIZ_LIVE=1` nor `VIZ_DEV_SANDBOX=1` is set, `viz-config` ignores inherited `VIZ_CONFIG`/`VIZ_THREAD` and defaults to an isolated `dev` channel (`$XDG_STATE_HOME/viz-dev/dev/` + `$XDG_RUNTIME_DIR/viz-dev/dev.sock`) — `cargo run` can never reach `~/.local/state/viz`; explicit `--config` paths still resolve exactly as before.
- **`viz-testkit` + `viz-dev` (`just dev`):** Replaces ad-hoc sandboxes and duplicated test helpers. `just dev [tui|desktop|shell|server|cli|logs|reset|down]` supports `--peers N`, `--real` (overlays configured real harnesses onto isolated state), `--keep <name>`, and RAII process-group cleanup.
- **SQLx offline cache & coverage:** Commit `.sqlx/` (`SQLX_OFFLINE=true`) so `nix develop` / `just` stop recreating SQLite on every run; fix `just cov` (`LLVM_PROFILE_FILE` passthrough + `SIGTERM` daemon stop).
- **Testing pyramid (no Tear; Rust `viz-mock-acp`):**
  1. Synchronous colocated unit tests (`#[cfg(test)]` / `tests.rs`) for pure internal logic (no `#[tokio::test]`, no I/O, no mocks).
  2. `proptest` for pure property invariants.
  3. Integration & black-box E2E (`viz-server/tests`, `viz/tests/e2e`) with dev-only Rust `viz-mock-acp` (replacing 2.5k-line `echo_acp.py`).
  4. TUI: `ratatui::TestBackend` + `insta` scenes over `viz-app::fixture` + focused real-PTY E2E smoke tests.
  5. Desktop: Rune `App::headless_runtime` + `accessibility_json()` + `verify_memos(STRICT)` + `app-audit --strict` + light/dark `--snap`.

---

## 3. Crate Map

| Crate | Owns |
|---|---|
| `viz-protocol` | IDs, domain types, typed `Method`s, JSON RPCs, push events, `HarnessCatalog` & `ResolvedSettings` |
| `viz-config` | `ConfigRoot`/`StateRoot`, `Root::{Default, Dir, Channel}`, `config.toml`, `Secret::{File, Env}`, `ClientConfig::endpoints()` |
| `viz-rpc` | `[u32 len][json]` framing, negotiated `Client::call::<M>`, Unix + tailnet `whois`, duplex test transport |
| `viz-git` | Repo root, worktrees, branches, bot-home auto-commit via `git` CLI (zero status/diff) |
| `viz-acp` | ACP subprocess supervision, `probe`, `HarnessEvent` (incl. `Plan`), strict `reconcile`, always-full-access permissions |
| `viz-server` | SQLite store (`store/`), typed `Execution` actors (`threads/`), `catalog/`, `api/`, `bots/` (`ThreadBus`), `peers/`, `worktrees/`, `usage/` |
| `viz-client` | Negotiated `WorkspaceClient`, multi-env `FleetClient`/`FleetState`, revision stamps, independent resubscribe |
| `viz-app` | Shared UI-neutral `WorkspaceTree`, `ThreadContext`, `TimelineModel`, `Tabs`, `Drafts`, `Action`, 5 slash cmds, `@`, `highlight`, themes, brands, `fixture` |
| `viz-tui` | From-scratch fullscreen Ratatui client (OpenCode-inspired, no LOC budget) |
| `viz-desktop` | Direct Rune `32c1408906` + `rune-kit-core` client (OpenCode Dev-inspired; separate Nix output) |
| `viz` | Slim CLI, `server`, `tui`, `tests/arch.rs`, `tests/e2e/` |
| `viz-testkit` / `viz-dev` / `viz-mock-acp` | Dev-only unshipped sandbox library, `just dev` lifecycle CLI, and schema-typed Rust mock ACP harness |

---

## 4. Execution Waves (from `main @ d09dec4`)

| Wave | State | Scope & Exit Gate |
|---|---|---|
| **W1 · Hygiene, Deletion & Dev Foundation** | ✅ | Update tracked docs; delete Git review (`changes.rs`, `files.rs`, `history.rs` `log`/`head`, `git.status`/`git.diff`, `viz repo status|diff`, `/diff`, `worktrees.rs` status preflight), `thread.steer`, public `agent.show_local`, and **all `AccessMode`/permission code** (always full-access; drop `threads.access` from fresh `0001_schema.sql`); prune `arch.rs` (drop lexer, `Arc<Mutex>` grep, blanket unit-test ban; drop `multiple_inherent_impl`; add 800-LOC ratchet); commit `.sqlx/` offline cache & fix `just cov`; normalize brand SVGs; build `viz-testkit` + debug `dev` channel + `just dev` (delete `scripts/sandbox`). **Gate:** `just verify`, `just db-check`, `just dev`, `just build`. |
| **W2 · Typed Wire & Sync Contract** | ✅ | Declarative `Method` / `macro_rules!` + negotiated `Client::call::<M>` (delete all downcasts/`unexpected` helpers); `PROTOCOL_VERSION = 3` (`SubscriptionId`, `StreamRevision`, inline `StreamPrefix`/`StreamOverlay`, targeted summary events, `Hello.server_instance_id`, idempotent `TurnId` on `ThreadSend`, `EntryData::Plan`, `HarnessPresence`, `HarnessCatalog` types & `HarnessesRefresh`). **Gate:** protocol/wire tests green, zero response downcasts outside transport. |
| **W3 · Modular Server, Strict Catalog & Idle LRU** | ✅ | **W3.0:** Replace 2.5k-line `echo_acp.py` with a dev-only schema-typed Rust `viz-mock-acp` binary alongside `viz-testkit` (zero Python test dependency, fast startup, typed scenarios). **W3.1–W3.3:** Split `store.rs` per table (drop `queued` turn status & `turns_queue` index from fresh `0001_schema.sql`; delete `thread.cancel_queued` & `queued_turns` wire/client/TUI references atomically with steer-on-send; fix `fetch_turns_for` entryless failed turns), `threads.rs` (typed `Execution` enum with tool-safe steer-on-send replacing queueing, claim-time `ResolvedSettings`, `ThreadBus` decoupling `bots/`), `rpc.rs` (`api/*`), `server.rs`; fix Discord reconnect loop + pure format tests; ship generation-safe idle LRU (`max_idle_harnesses = 4`, default `idle_timeout_secs = 300` + optional per-harness `idle_timeout_secs` override, tracked teardown); promote ACP `Plan` to `EntryData::Plan`; ship `HarnessCatalog` (concurrent startup probe + 3–5s grace + lazy targeted per-model discovery with forced restore + `ResolvedSettings` gate everywhere + loud `Link::reconcile` failure). **Gate:** invalid harness/model/thinking creates zero DB rows/worktrees; live mismatch fails turn loudly; steering on busy thread cancels/re-prompts cleanly; idle LRU & tracked exit tests pass; files under ratchet. |
| **W4 · `viz-client` Fleet & `viz-app` Shared Core (+ CLI Cleanup)** | ✅ | Build multi-env `FleetClient`/`FleetState` (decoupled RPCs, independent per-thread resubscribe) in `viz-client`; extract `viz-app` (`WorkspaceTree`, `ThreadContext`, `TimelineModel`, `Tabs`, `(EnvId, ThreadId)` serialized drafts, `Action` registry, 5 local slash cmds, `@` completion, `highlight` via `rune-highlights`, base16 `Roles`, `Brand::svg -> &'static str`, `fixture`); refactor `viz` CLI & completions onto `viz-client` (`viz harness list|refresh`, `--option`). **Gate:** multi-env reconnect/lag/draft/tree tests green; CLI has zero duplicate connection/config code. |
| **W5 · From-Scratch `viz-tui` (OpenCode-Inspired)** | ✅ | Delete old `crates/viz-tui/src/*`; rebuild in 4 vertical slices: **(1)** TEA core, `keymap::ACTIONS`, `SelectDialog<T>`, `DialogStack`, RAII `TerminalGuard` + Kitty keyboard, tabs, multi-env sidebar, composer + `$EDITOR` (send steers when busy), elicitation forms, presence; **(2)** GFM Markdown + table engine + `rune-highlights`, tool cards & ACP diffs, `ratatui-image` 13 + `resvg`, right Context Panel (≥168-col dual-dock); **(3)** 5 slash cmds, `@`, attachments, catalog-validated pickers; **(4)** search, worktrees/fork, agents, usage, rename/archive/unread/delete. Visual shell gets a 2-variant bake-off. Also added lossless `0001` → `0002` SQLite upgrade migration with automatic pre-migration `VACUUM INTO` backup and completed a 3-way entire-repo audit & hardening sweep. **Gate:** `TestBackend` + `insta` scenes + focused real-PTY E2E smoke suite green; zero stubs. |
| **W6 · Direct Rune `viz-desktop` & Release Hardening** | active | Re-add `crates/viz-desktop` pinned to Rune `32c1408906` (`shell-layout`, `[profile.dev.package."*"] opt-level = 2`, vendored `Inter` + `OpenMono`) + split Nix outputs (`packages.viz` & `packages.viz-desktop`); 3 slices: **(1)** spine, `Roles`→`Kit`, `TabStrip`/`Sidebar`/`Timeline`/scenes (2-variant bake-off); **(2)** `composer`/validated pickers/Elicitation Form/Command Palette; **(3)** Context Panel (+ "Open folder" on bots), Usage footer popover, prefs, `.desktop` entry/icon; verify real-provider `viz usage` & startup probes; full `just verify` + `just build`. **Gate:** `app-audit --strict`, `headless_runtime` + `verify_memos(STRICT)` + `a11y_audit()`, light/dark `--snap`, both Nix packages build cleanly. |

---

## 5. Open Follow-ups

- **Usage limits untested against real providers** (agents may not touch real credentials): verify Claude/Codex/OpenCode/Antigravity shapes on first real `viz usage` after deploying.
- **Shell completions:** dynamic for all shells (`CompleteEnv`) with custom Nushell `EnvCompleter` until upstream `clap_complete_nushell` merges clap PR #5841; no completion tests per user preference.
