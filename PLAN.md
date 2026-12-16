# `viz` Plan (v5 — Radical Simplicity)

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
> SQLite remembers conversations. Git remembers repositories. Harnesses manage sessions. Clients render current state.
>
> If something interrupts execution, show me what happened and let me continue.

---

## 0. Rules & Accepted Trade-Offs

**Preserved from W0–W1 (already landed & clean):**
- Strict XDG/Nix split: read-only `$XDG_CONFIG_HOME/viz` (`ConfigRoot`, `Secret::{File, Env}` only) and writable `$XDG_STATE_HOME/viz` (`StateRoot`).
- Direct tailnet transport: `Endpoint::{Local, Unix, Tailnet}` with mutual host `tailscaled` `whois` admission (`viz-rpc/src/tailnet.rs`).
- Pinned latest Rune `dev` + `rune-kit-core` in `Cargo.toml` (bump before desktop work; Rune needs no `[patch.crates-io]`).

**Accepted on purpose (DO NOT build tables, triggers, or state machines to "fix" these):**
- A crash mid-turn marks the turn `interrupted`; the user presses Retry.
- A lost RPC reply can occasionally duplicate a send; the user deletes the duplicate. (`agent spawn --key` is covered by `UNIQUE(parent, key)` on `children`.)
- Pending ACP questions live in memory and vanish on daemon restart alongside the harness.
- A Discord reply can be lost if the daemon dies between turn end and Discord POST; the answer stays in the thread transcript.
- Recurring schedules missed while the machine sleeps are skipped. Overdue one-shot reminders fire once.
- Spawning a subagent on an offline peer fails immediately rather than queueing. A remote child's caretaker wait for bot wakeup is held in memory and is lost on a daemon restart; the user retries.
- Bot memory consolidation ("dreaming") is just a scheduled prompt (`[[bots.<h>.schedule]]`), not a worktree/merge engine.
- Worktree management uses plain `git worktree`; startup sweeps orphan dirs under `$STATE/worktrees/` with no WAL table.
- Agents & bots talk to `viz` via the `viz` CLI or a thin MCP bridge (`viz mcp --thread <id>` / ACP-hosted MCP) over the `0600` socket — no HMAC segment tokens or multi-tier auth theater.
- When a bot's subagent finishes, `viz-server` records a `TaskResult` entry and queues a home turn so the bot wakes up automatically.

### Refactor Agent Stack

| Role | Model | Harness / Flags |
|---|---|---|
| **Main orchestrator** | Gemini 4 Neon (High) | `agy` (`gemini-4-neon`, `high`) |
| **Complex implementations** | Claude Opus 5.5 (High) | `claude` (`--harness claude --model opus --thinking high`) or `agy` (`claude-opus-5-5`) |
| **Focused implementations & sweeps** | DeepSeek V4.1 Flash (Max) | `dsh` (`--harness dsh --model '["opencode-go","deepseek-v4.1-flash"]' --thinking max`) |
| **Code & architecture review** | GPT-6.3 Astra (High) | `codex` (`--harness codex --model gpt-6.3-astra --thinking high`) |

---

## 1. Target Schema (~105 LOC, 6 Tables + FTS5, 1 Trigger)

TEXT IDs (`thr_…`, `trn_…`, `ent_…`, `tmr_…`) for readable `sqlite3` debugging. JSON columns are owned by Rust `serde` types (no JSON-field `CHECK` trees). A thread's project is the Git main repository root of its `cwd`, derived automatically; the optional top-level `projects` list in `config.toml` only pins repositories shown even without threads.

```sql
CREATE TABLE threads (
    id           TEXT PRIMARY KEY,
    title        TEXT NOT NULL DEFAULT '',       -- auto-title fills only ''
    repo         TEXT NOT NULL,                  -- git main repo root of cwd, or cwd outside git
    cwd          TEXT NOT NULL,
    worktree     TEXT UNIQUE,                    -- managed worktree under $STATE/worktrees/
    harness      TEXT,
    model        TEXT,
    options_json TEXT NOT NULL DEFAULT '{}',     -- desired session options
    permissions  TEXT NOT NULL DEFAULT 'ask' CHECK (permissions IN ('ask','allow')),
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

-- Real LLM turns only (no configure/switch/open/repo/flush/unprompted rows).
CREATE TABLE turns (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    id          TEXT NOT NULL UNIQUE,
    thread_id   TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    status      TEXT NOT NULL CHECK (status IN
                    ('queued','running','completed','failed','cancelled','interrupted')),
    prompt_json TEXT NOT NULL,                   -- { text, attachments: [digest] }
    origin      TEXT NOT NULL DEFAULT 'user',    -- user | agent | discord | timer
    reply_to    TEXT,                            -- Discord channel id if replying to a DM
    error       TEXT,
    usage_json  TEXT,
    created_at  INTEGER NOT NULL,
    ended_at    INTEGER
) STRICT;
CREATE UNIQUE INDEX turns_one_running ON turns(thread_id) WHERE status = 'running';
CREATE INDEX turns_queue ON turns(thread_id, seq) WHERE status = 'queued';
CREATE INDEX turns_thread ON turns(thread_id, seq);

-- Unified transcript. Tool calls UPDATE in place by `id`; huge tool outputs truncated once on ingest.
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

-- Thread-owned prompt attachments (images/files). Cleaned up automatically via ON DELETE CASCADE.
CREATE TABLE attachments (
    thread_id  TEXT NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
    digest     TEXT NOT NULL,
    mime       TEXT NOT NULL,
    name       TEXT NOT NULL,
    data       BLOB NOT NULL,
    PRIMARY KEY (thread_id, digest)
) STRICT;

-- One-shot reminders (recurrence IS NULL) and recurring bot schedules (config-synced or dynamic).
CREATE TABLE timers (
    id          TEXT PRIMARY KEY,
    bot         TEXT NOT NULL,
    due_at      INTEGER NOT NULL,
    recurrence  TEXT,                            -- cron expr; NULL = one-shot reminder
    prompt      TEXT NOT NULL,
    reply_to    TEXT
) STRICT;
CREATE INDEX timers_due ON timers(due_at);

-- Subagents spawned by threads on this environment (targeting local or peer envs).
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

## 2. Wire, Runtime & Frontend Design

- **Wire (`viz-protocol` + `viz-rpc`):**
  - Single framing everywhere: `[u32 len][UTF-8 JSON]`. Delete `postcard`, `encoding.rs`, `mux.rs`, and `uri.rs`.
  - Keep `viz-rpc/src/tailnet.rs` mutual `whois` admission. Clients and daemons dial each configured environment directly on one connection.
  - **~25 plain typed JSON RPCs** (`hello`, `workspace.snapshot`, `thread.{launch,get,entries,send,stop,steer,update,move,fork,delete,wait,cancel_queued,subscribe,unsubscribe}`, `question.answer`, `agent.{spawn,list,show,send,wait,answer,cancel}`, `git.{status,diff,branches,worktrees}`, `file.{read,browse}`, `attachment.get`, `search`, `bot.{remind,reminders,cancel_reminder}`) + **~6 push events** (`ThreadsChanged`, `ThreadDeleted`, `EntryUpserted`, `StreamDelta`, `ThreadLive`, `Notice`).
  - Attachments travel as base64 inside normal JSON RPCs (modest size cap).
- **Server (`viz-server`):**
  - Single WAL SQLite pool (`synchronous=NORMAL`), one `ThreadActor` per active thread, in-memory `HashMap` for pending ACP questions (`oneshot::Sender`), ~50ms coalesced ephemeral `StreamDelta` broadcast (zero streaming SQLite writes), in-place `entries` upserts at durable boundaries.
  - **Bots (~500 LOC):** home thread in `$STATE/bots/<handle>/`, read `USER.md`/`SOUL.md`/`MEMORY.md` on fresh session open, best-effort `git add -A && git commit` after home turns if `.git` exists, single 30s timer loop for reminders + config schedules (no catch-up), simple Discord DM bridge (owner DMs → home turn with `reply_to`, turn end → chunk & POST unless `NO_REPLY`, typing indicator while running), automatic bot wakeup (`TaskResult` + home turn) when a bot's subagent finishes, and thin MCP tools (`agent.*`, `remind`, `search`) over the `0600` socket.
- **ACP (`viz-acp`):**
  - Define one small internal `HarnessEvent` enum (`TextDelta`, `ThoughtDelta`, `Tool` (full snapshot; finished once its status is terminal), `Question`, `Usage`, `Options`, `Commands`, `Title`, `Compaction`, `Error`, `Notice`, `TurnDone`, `Exited`) and map ACP v1 directly into it — eliminating v1↔v2 JSON/diff/base64 roundtrips, `turn_driver` replay/outbox FSM, and `failure.rs` certainty matrices.
  - One harness process (own process group, killed on drop) per `Session`; one adapter task owns normalization state and mints `EntryId`s. Restore = `session/resume`, else muted `session/load`, else fresh session + transcript seed on the first prompt. ACP v1 has no steer.
- **Client (`viz-client`), CLI (`viz`), TUI (`viz-tui`), Desktop (`viz-desktop`):**
  - **Zero `sqlx` / zero `client.sqlite` / zero offline outbox in `viz-client`.** Drafts autosave per thread to `$STATE/client/drafts/<thread_id>.md`; composer clears only when `thread.send` returns OK.
  - Per-environment connection task maintaining an in-memory `Workspace` snapshot + live `StreamDelta` overlay; reconnect refetches snapshots.
  - Unified `@` completion (files, threads, bots, models) + `/` commands; shared turn grouping, formatting, and base16 themes live in `viz-client`.
  - Fullscreen alternate-screen `viz-tui` (~6k LOC) that is a full-fledged modern TUI: **Vim-style navigation keys** (`j`/`k`, `g`/`G`, `h`/`l` between panes, etc.) for moving through the thread list, transcript and dialogs; the **composer is a normal text box** (standard editing keys, no modal Vim) with a keybind to edit the draft in `$VISUAL`/`$EDITOR` like other agent TUIs; **mouse support** (click to focus/select threads and entries, scroll, drag-select, click links), bracketed paste, resize, and **Kitty graphics protocol** images when the terminal supports it — full-color harness/provider brand icons and inline images (attachments, image tool outputs, anything a harness would render via Kitty) — with automatic capability detection and graceful fallback (Sixel/iTerm2 if cheap via the same library, else halfblocks / plain glyphs). Direct Rune + `rune-kit-core` `viz-desktop` (~7–9k LOC), **rewritten from scratch** (delete the pre-v5 crate wholesale; keep only `icons/files/`). Visual language inspired by OpenCode Dev (`~/Projects/opencode-ref/packages/desktop`, successor to the archived opencode-rune: flat surfaces, hairline borders, soft cards, quiet pills, split diffs) and conventional Rune code structure — but not its architecture (no plugin host, kernel, storage engine, or browser). **Thread tabs** across the top (like OpenCode Dev: harness brand badge + working/unread/waiting dot, close, `+` new) over one workspace screen: sidebar (environments → repos → threads, bots) · thread timeline + composer · Git changes/diff inspector. Colours stay **base16**: themes come from viz-client's base16 schemes, mapped onto semantic roles (background layers, surface/card, hairline, text tiers, accent, diff add/remove, status) in one small mapping (`viz-client::theme::Roles::derive`) shared with the TUI. Design, module layout and build order: [docs/evals/desktop-design.md](docs/evals/desktop-design.md).

### Libraries (don't reinvent the wheel)

Reach for these by default; hand-roll only what they genuinely can't do.

| Area | Use | Instead of |
|---|---|---|
| RPC framing | `tokio-util` `LengthDelimitedCodec` (+ `serde_json`) | hand-rolled `frame.rs` |
| MCP bridge (`viz mcp`, ACP-hosted MCP) | **`rmcp`** (official Rust MCP SDK; each `mcp/message` served via `OneshotTransport`) | hand-rolled MCP JSON-RPC in `viz-acp/src/mcp.rs` |
| ACP | `agent-client-protocol` `Client.v1()` connection builder + v1 schema types, mapped straight to `HarnessEvent` | v1↔v2 reshaping, `turn_driver`, own normalizer |
| Reconnect backoff | `backon` | hand-written retry loops |
| Shutdown / task lifetime | `tokio-util` `CancellationToken` + `TaskTracker` | ad-hoc shutdown plumbing |
| Atomic draft files | `tempfile::NamedTempFile::persist` | manual write+rename |
| Already in use (keep) | `sqlx`, FTS5, `croner`, `git` CLI, `process-wrap`, `listenfd`, `sd-notify`, `serenity`, `clap`, `nucleo-matcher`, `pulldown-cmark`, `similar`, `insta`, `proptest` | — |

**Evaluated (decided before W3):**
- ~~TUI images~~ → **decided:** `ratatui-image` 13 (`default-features = false, features = ["crossterm"]`; pin `=13.0.0-rc.2` until 13.0.0) for brand icons and transcript images (`SlicedImage` for scrolling), `resvg` (minimal features) rasterizing vendored SVGs at cell size. Skip the capability query under `$TMUX`/`$ZELLIJ` → halfblocks/glyphs. Our own row writer must honour `ForcedWidth` placeholder cells; send an explicit Kitty delete for evicted image ids (upstream lacks it). Mouse: crossterm capture, Shift for native selection; OSC 8 links via raw cell symbols. See [docs/evals/tui-images.md](docs/evals/tui-images.md).
- ~~TUI Vim composer~~ → **superseded:** the composer is a plain `tui-textarea-2` text box with standard (non-modal) editing keys plus an open-in-`$VISUAL`/`$EDITOR` keybind; Vim keys are for navigation only. (Earlier evaluation: [docs/evals/tui-editor.md](docs/evals/tui-editor.md).)
- ~~Shared syntax highlighter~~ → **decided:** `rune-highlights` (already linked via `rune-kit-core`; pure Rust, +0 on desktop, ~3 ms/10k lines, incremental sessions) behind a ~100-LOC role-mapping `viz-client::highlight` module; `syntect`+`two-face` is the fallback. See [docs/evals/highlighter.md](docs/evals/highlighter.md).

### ACP permissions (full support)

viz never auto-approves on the harness's behalf. ACP `session/request_permission` is a first-class, in-memory pending question:

- **Protocol:** `Question` becomes a data-carrying enum — `Permission { tool: EntryId, title, options: [PermissionChoice { id, label, kind: AllowOnce | AllowAlways | RejectOnce | RejectAlways }] }` (linked to the tool-call entry so clients show the command / diff being approved) or `Form { message, fields }` (ACP elicitation). Answers: `Permission { option_id }`, `Accept { fields }`, `Decline`, `Cancel`. Selection is by option id only; "always" choices are remembered by the harness, not by viz.
- **Server:** the thread actor holds pending permission requests in memory (vanish on restart with the harness, like all questions), publishes them via `ThreadLive::WaitingQuestion` / subscribe baselines, resolves them from `question.answer` (users) or `agent.answer` (parent agents answering their subagents). Turn cancel / exit withdraws them.
- **Policy:** one per-thread `permissions` setting — `ask` (default) or `allow` (server answers AllowOnce immediately, for unattended bots/subagents); defaults configurable per harness / bot in `config.toml`, overridable per thread (`thread.update`). Harness-native modes (e.g. Claude `acceptEdits`/`bypassPermissions`, Codex sandbox modes) stay ordinary harness options. No viz-side rule engine.
- **Clients:** permission prompt shows the tool call (command, path, diff) with keyboard shortcuts (TUI: `y` allow once, `a` allow always, `n` reject, `Esc` cancel) and buttons on desktop; a thread waiting on permission is highlighted in the sidebar and raises a notification.

### Subscription usage & brand icons

Research: [docs/evals/usage-limits-and-icons.md](docs/evals/usage-limits-and-icons.md) (how T3 Code does it, per-provider sources, brand terms).

- **Usage limits** — one in-memory `subscriptions` service per environment in `viz-server` (5-minute refresh + manual `subscriptions.refresh`, plus pushes from harness events; keeps last-good values; no SQLite, no config table). Wire: `WorkspaceSnapshot.subscriptions` + `Event::SubscriptionsChanged`. Each provider yields windows (`5h`, `weekly`, …) with used %, resets-at. Sources:
  - **Claude:** OAuth usage endpoint with Claude Code's own credentials (undocumented → tolerate shape drift, keep last-good) and `rate_limit` events from the harness when present.
  - **OpenAI/Codex:** official `codex app-server` `account/rateLimits/read` + `account/rateLimits/updated`.
  - **OpenCode:** documented `GET https://opencode.ai/inference/go/v1/usage` with the configured key.
  - **Antigravity:** only the official `agy usage --json` (ToS forbids using its credentials directly).
  - Desktop: sidebar-footer popover (brand mark, bars with pace tick, reset countdown); TUI: `/usage` view. Budget ~800–1,050 LOC total; one HTTPS client dependency (`reqwest` + rustls).
- **Brand icons** — official marks for `agy`, `claude`, `codex`/OpenAI, `dsh` (DeepSeek), `omp`, `opencode`, `pi` (+ providers), vendored once as normalized SVGs with a `SOURCES.md` (source URL + terms) in a shared location both frontends use (desktop renders via Rune `Icon::svg` — needs literal `fill="#…"` attributes, not CSS; TUI rasterizes for Kitty graphics). Full-color where the brand offers it; OpenAI and OpenCode only ship monochrome/two-tone marks → theme-specific light/dark variants. Unknown ids fall back to the generic glyph. ~150–250 LOC plus assets.

---

## 3. Crate Map & Target Size (~145k → ~25–35k LOC)

Consolidate 13 crates → **10 crates** (delete `viz-platform`, `viz-transcript`, `viz-draft-markdown`; move base16 themes out of `viz-config` into `viz-client`):

| Crate | Today (`src/`) | Target | Owns |
|---|---:|---:|---|
| `viz-protocol` | 6.2k | **~1.4k** | IDs, domain types, ~25 JSON RPCs, ~6 push events |
| `viz-config` | 2.1k | **~0.9k** | `ConfigRoot`/`StateRoot`, `config.toml`, `Secret::{File, Env}`, endpoints |
| `viz-rpc` | 1.5k | **~0.6k** | `[u32 len][json]` framing, Unix + tailnet `whois` client/server |
| `viz-git` | 3.7k | **~1.5k** | Git checkout, worktree, status, diff, branches via `git` CLI |
| `viz-acp` | 12.4k | **~3.0k** | ACP subprocess supervision + direct `HarnessEvent` normalization |
| `viz-server` | 32.2k | **~4.5k** | 6-table SQLite, thread actors, peer delegation, Discord + timers bots |
| `viz-client` | 9.2k | **~2.5k** | Per-env connections, `Workspace` store, per-thread drafts, turns, commands, `@`, themes |
| `viz-tui` | 7.1k | **~6k** | Guarded alternate-screen Ratatui frontend (Vim-style navigation, plain composer + `$EDITOR`) |
| `viz-desktop` | 33.9k | **~8.0k** | Direct Rune + `rune-kit-core` 3-pane desktop frontend |
| `viz` (binary) | 4.0k | **~1.8k** | CLI, daemon launch, TUI/desktop entrypoints, `tests/arch.rs`, `tests/e2e/` |
| **Total `src/` + SQL** | **~119k** | **~27k** | *(+ ~4–5k focused E2E/integration tests vs 26k today)* |

---

## 4. Execution Waves

| Wave | State | Scope |
|---|---|---|
| **W0 · Reset spec** | ✅ | Rewrite `AGENTS.md` + `PLAN.md`; clean abandoned W2 branches |
| **W1 · Protocol, RPC & crate consolidation** | ✅ | Consolidate 13 → 10 crates; JSON RPCs + 6 events over `LengthDelimitedCodec`; keep `tailnet.rs`, delete `mux.rs`/`postcard`; slim `viz-git`/`viz-config`. Downstream crates (`viz-acp`, `viz-server`, `viz-client`, `viz-tui`, `viz-desktop`, `viz`) intentionally left broken until their wave rewrites them |
| **W2 · Fresh `viz-acp`, slim `viz-git`, fresh `viz-server`** | — | Direct `HarnessEvent` ACP; strip bot/watch bloat from `viz-git`; 6-table SQLite + ~4.5k-LOC `viz-server` (threads, streaming, subagents, ~500-LOC bots/Discord/timers); focused E2E suite |
| **W3 · Thin `viz-client`, CLI & fullscreen `viz-tui`** | — | Direct `WorkspaceClient` + per-thread drafts + `@`/`/` + themes; slim `viz` CLI; guarded alternate-screen `viz-tui` with Vim-style navigation |
| **W4 · Direct Rune `viz-desktop` + `nix build`** | — | Wipe and rewrite: tabbed opencode-rune-inspired Rune + `rune-kit-core` desktop on base16 roles, headless light/dark snapshots, `app-audit`; the single `viz` package always ships the desktop entry + icon (no Home Manager toggle); full `just verify` + `just build` |
