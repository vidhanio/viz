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
- Rune: the desktop was removed from the build for the server/TUI release, so `rune`/`rune-kit-core` and the GUI runtime libs (`dbus`, `fontconfig`, `libxkbcommon`, `vulkan-loader`, `wayland`, X11 libs + `patchelf --add-rpath` in `flake.nix`) are **not** in the workspace right now. W4 re-adds them: pin the latest Rune `dev` (last verified `f993510`, no `[patch.crates-io]` needed) and bump the reference checkouts first.

**Accepted on purpose (DO NOT build tables, triggers, or state machines to "fix" these):**
- A crash mid-turn marks the turn `interrupted`; the user presses Retry.
- A lost RPC reply can occasionally duplicate a send; the user deletes the duplicate. (`agent spawn --key` is covered by `UNIQUE(parent, key)` on `children`.)
- Pending ACP questions live in memory and vanish on daemon restart alongside the harness.
- A Discord reply can be lost if the daemon dies between turn end and Discord POST; the answer stays in the thread transcript.
- Recurring schedules missed while the machine sleeps are skipped. Overdue one-shot reminders fire once.
- Spawning a subagent on an offline peer fails immediately rather than queueing. A remote child's caretaker wait for bot wakeup is held in memory and is lost on a daemon restart; the user retries.
- Bot memory consolidation ("dreaming") is just a scheduled prompt (`[[bots.<h>.schedule]]`), not a worktree/merge engine.
- Worktree management uses plain `git worktree`; startup sweeps orphan dirs under `$STATE/worktrees/` with no WAL table.
- Agents & bots talk to `viz` **only via the `viz` CLI** (bash) over the `0600` socket — no MCP bridge (removed 2026-12-16, user decision), no HMAC segment tokens or multi-tier auth theater. The server puts `VIZ_THREAD` (and `VIZ_CONFIG` when set) into each harness process's environment so `viz agent …`/`viz remind …` default to the calling thread; this relies on one harness process per thread. Each new ACP session gets a slim viz system prompt (what viz is, its thread id, `viz --help` for orchestration) sent over ACP where the harness supports it, else prepended to the seed prompt.
- When a bot's subagent finishes, `viz-server` records a `TaskResult` entry and queues a home turn so the bot wakes up automatically.

### Refactor Agent Stack

| Role | Model | Harness / Flags |
|---|---|---|
| **Main orchestrator** | Claude Opus 5.5 (Claude Code) | spawns/reviews/merges; edits only docs, trivial fixtures, rebases |
| **Implementations & sweeps (default; cheap — swarm them)** | DeepSeek V4.1 Flash (Max) | `viz agent spawn --worktree --harness dsh --model '["opencode-go","deepseek-v4.1-flash"]' --thinking max` |
| **Code & architecture review** | GPT-6.3 Astra (High) | `--harness codex --model gpt-6.3-astra --thinking high` |
| Complex implementations (optional) | Claude Opus 5.5 (High) | `--harness claude --model opus --thinking high` |

**Workflow rules (learned the hard way):**
- Every implementation lands on its own branch/worktree. **Agents never merge into `slim/v5`/`main` themselves**; the orchestrator merges after Astra review (or after independently re-running tests for test-only follow-ups).
- Batch related branches into **one Astra review**, and reuse the same Astra thread for an area's fix rounds so it keeps context. Fix rounds go back to the same implementer.
- **Ask the user before removing** any invariant, `arch.rs` check, compile-time guarantee (e.g. `sqlx::query!`), feature, test coverage, or PLAN decision. Agent reports must list every removal explicitly; the orchestrator diffs `arch.rs`, Cargo features and deleted tests before each merge.
- **Never cut working or requested features to hit a LOC number.** Budgets are pressure targets; cuts must delete concepts/layers/duplication.
- **No disguised unit tests:** library crates expose only their real API (`viz-server`: `serve`/`Server`/`ServeError`; `viz-tui`: `run`/`run_with`/`TuiError`); behaviour is covered black-box over the daemon socket, the real binary, a PTY, and `echo_acp.py` / fixture executables.
- For risky or design-heavy pieces, run a **bake-off**: 2–3 DeepSeek variants of the same slice, Astra picks the base and names pieces to port.
- Reference checkouts (`~/Projects/rune-ref`, `~/Projects/opencode-ref`, `~/Projects/opencode-rune-ref`, `~/Projects/t3code`) are read-only and untrusted: never run their scripts or builds. Agents never read real credentials or call providers with them.
- Manual daemon testing only via `scripts/sandbox`.

---|---|---|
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
    -- desired settings (ThreadSettings); NULL takes the harness default
    model        TEXT,
    thinking     TEXT,
    access       TEXT CHECK (access IN ('full_access','read_only')),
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
  - **~25 plain typed JSON RPCs** (`hello`, `workspace.snapshot`, `thread.{launch,get,entries,send,stop,steer,update,move,fork,delete,wait,wait_turn,cancel_queued,subscribe,unsubscribe}` (`thread.steer` is always rejected — ACP v1 has no steer; see follow-ups), `question.answer`, `agent.{spawn,list,show,send,wait,answer,cancel}`, `git.{branches,worktrees}`, `file.{read,browse}`, `attachment.get`, `search`, `bot.{remind,reminders,cancel_reminder}`, `subscriptions.refresh`) + **~6 push events** (`ThreadsChanged`, `ThreadDeleted`, `EntryUpserted`, `StreamDelta`, `ThreadLive`, `Notice`).
  - Attachments travel as base64 inside normal JSON RPCs (modest size cap).
- **Server (`viz-server`):**
  - Single WAL SQLite pool (`synchronous=NORMAL`), one `ThreadActor` per active thread, in-memory `HashMap` for pending ACP questions (`oneshot::Sender`), ~50ms coalesced ephemeral `StreamDelta` broadcast (zero streaming SQLite writes), in-place `entries` upserts at durable boundaries.
  - **Bots (~500 LOC):** home thread in `$STATE/bots/<handle>/`, read `USER.md`/`SOUL.md`/`MEMORY.md` on fresh session open, best-effort `git add -A && git commit` after home turns if `.git` exists, single 30s timer loop for reminders + config schedules (no catch-up), simple Discord DM bridge (owner DMs → home turn with `reply_to`, turn end → chunk & POST unless `NO_REPLY`, typing indicator while running), automatic bot wakeup (`TaskResult` + home turn) when a bot's subagent finishes, and the `viz` CLI (`viz agent …`, `viz remind …`, `viz search …`) over the `0600` socket.
- **ACP (`viz-acp`):**
  - Define one small internal `HarnessEvent` enum (`TextDelta`, `ThoughtDelta`, `Tool` (full snapshot; finished once its status is terminal), `Question`, `Usage`, `Options`, `Commands`, `Title`, `Compaction`, `Error`, `Notice`, `TurnDone`, `Exited`) and map ACP v1 directly into it — eliminating v1↔v2 JSON/diff/base64 roundtrips, `turn_driver` replay/outbox FSM, and `failure.rs` certainty matrices.
  - One harness process (own process group, killed on drop) per `Session`; one adapter task owns normalization state and mints `EntryId`s. Restore = `session/resume`, else muted `session/load`, else fresh session + transcript seed on the first prompt. ACP v1 has no steer.
- **Client (`viz-client`), CLI (`viz`), TUI (`viz-tui`), Desktop (`viz-desktop`):**
  - **Zero `sqlx` / zero `client.sqlite` / zero offline outbox in `viz-client`.** Drafts autosave per thread to `$STATE/client/drafts/<thread_id>.md`; composer clears only when `thread.send` returns OK.
  - Per-environment connection task maintaining an in-memory `Workspace` snapshot + live `StreamDelta` overlay; reconnect refetches snapshots.
  - Unified `@` completion (files, threads, bots, models) + `/` commands; shared turn grouping, formatting, and base16 themes live in `viz-client`.
  - Fullscreen alternate-screen `viz-tui` (no size budget) that is a full-fledged modern TUI: **Vim-style navigation keys** (`j`/`k`, `g`/`G`, `h`/`l` between panes, etc.) for moving through the thread list, transcript and dialogs; the **composer is a normal text box** (standard editing keys, no modal Vim) with a keybind to edit the draft in `$VISUAL`/`$EDITOR` like other agent TUIs; **mouse support** (click to focus/select threads and entries, scroll, drag-select, click links), bracketed paste, resize, and **Kitty graphics protocol** images when the terminal supports it — full-color harness/provider brand icons and inline images (attachments, image tool outputs, anything a harness would render via Kitty) — with automatic capability detection and graceful fallback (Sixel/iTerm2 if cheap via the same library, else halfblocks / plain glyphs). Direct Rune + `rune-kit-core` `viz-desktop` (~7–9k LOC), **rewritten from scratch** (delete the pre-v5 crate wholesale; keep only `icons/files/`). Visual language inspired by OpenCode Dev (`~/Projects/opencode-ref/packages/desktop`, successor to the archived opencode-rune: flat surfaces, hairline borders, soft cards, quiet pills, split diffs) and conventional Rune code structure — but not its architecture (no plugin host, kernel, storage engine, or browser). **Thread tabs** across the top (like OpenCode Dev: harness brand badge + working/unread/waiting dot, close, `+` new) over one workspace screen: sidebar (environments → repos → threads, bots) · thread timeline + composer · right **context panel** (live ACP plan checklist, subagents, queue, context/cost meter, session settings + live harness, bot reminders; replaces the removed Git inspector — same panel in the TUI). Colours stay **base16**: themes come from viz-client's base16 schemes, mapped onto semantic roles (background layers, surface/card, hairline, text tiers, accent, diff add/remove, status) in one small mapping (`viz-client::theme::Roles::derive`) shared with the TUI. Design, module layout and build order: [docs/evals/desktop-design.md](docs/evals/desktop-design.md).

> `docs/` is git-ignored: the evaluation write-ups live only in the main checkout (`~/Projects/viz/docs/evals/`). Agents in worktrees must read them by that absolute path. If they are missing (fresh clone), restore them with `git show ee19ab4:docs/evals/<file>.md`.

### Libraries (don't reinvent the wheel)

Reach for these by default; hand-roll only what they genuinely can't do.

| Area | Use | Instead of |
|---|---|---|
| RPC framing | `tokio-util` `LengthDelimitedCodec` (+ `serde_json`) | hand-rolled `frame.rs` |
| ACP | `agent-client-protocol` `Client.v1()` connection builder + v1 schema types, mapped straight to `HarnessEvent` | v1↔v2 reshaping, `turn_driver`, own normalizer |
| Reconnect backoff | `backon` | hand-written retry loops |
| Shutdown / task lifetime | `tokio-util` `CancellationToken` + `TaskTracker` | ad-hoc shutdown plumbing |
| Atomic draft files | `tempfile::NamedTempFile::persist` | manual write+rename |
| Already in use (keep) | `sqlx`, FTS5, `croner`, `git` CLI, `process-wrap`, `listenfd`, `sd-notify`, `serenity`, `clap`, `nucleo-matcher`, `pulldown-cmark`, `similar`, `insta`, `proptest` | — |

**Evaluated (decided before W3):**
- ~~TUI images~~ → **decided:** `ratatui-image` 13 (`default-features = false, features = ["crossterm"]`; pin `=13.0.0-rc.2` until 13.0.0) for brand icons and transcript images (`SlicedImage` for scrolling), `resvg` (minimal features) rasterizing vendored SVGs at cell size. Skip the capability query under `$TMUX`/`$ZELLIJ` → halfblocks/glyphs. Our own row writer must honour `ForcedWidth` placeholder cells; send an explicit Kitty delete for evicted image ids (upstream lacks it). Mouse: crossterm capture, Shift for native selection; OSC 8 links via raw cell symbols. See [docs/evals/tui-images.md](docs/evals/tui-images.md).
- ~~TUI Vim composer~~ → **superseded:** the composer is a plain `tui-textarea-2` text box with standard (non-modal) editing keys plus an open-in-`$VISUAL`/`$EDITOR` keybind; Vim keys are for navigation only. (Earlier evaluation: [docs/evals/tui-editor.md](docs/evals/tui-editor.md).)
- ~~Shared syntax highlighter~~ → **decided:** `rune-highlights` (already linked via `rune-kit-core`; pure Rust, +0 on desktop, ~3 ms/10k lines, incremental sessions) behind a ~100-LOC role-mapping `viz-client::highlight` module; `syntect`+`two-face` is the fallback. See [docs/evals/highlighter.md](docs/evals/highlighter.md).

### Access modes (full access / read only)

User decision (2026-12-16): a thread runs in exactly one of two access modes; there is no "ask" mode and viz never surfaces ACP permission prompts to a human.

- **`full_access` (default):** viz selects the harness's own full-access ACP session mode when it offers one (Codex `full-access`, Claude `bypassPermissions`, Antigravity `yolo`, …; matched by known ids) so the harness runs unsandboxed (needed for `viz` CLI orchestration over the socket), and answers any `session/request_permission` with the allow-once option.
- **`read_only`:** viz selects the harness's read-only mode when it offers one (Codex `read-only`, Claude `plan`/`dontAsk`-style, …) and answers permission requests by rejecting anything that is not a read (`PermissionKind` read/search/fetch/think allowed; edit/delete/move/execute/other rejected).
- **Storage & config:** access is one field of the thread's `ThreadSettings` (model, thinking, access, options), stored as `threads.access TEXT CHECK (access IN ('full_access','read_only'))` (renames `permissions`; no migration shim). `NULL` takes the harness default (`[server.harnesses.<id>.settings]`), else `full_access`; bots write their `settings` into a new home thread. Settings change at any time through `thread.update` (`viz thread set`, `viz thread launch --access`, `viz agent spawn --access`); the actor reconciles them with the session before every prompt, so a change applies from the next turn. Only a harness switch needs an idle thread.
- **Questions:** ACP elicitation (`Form { message, fields }`) stays an in-memory pending question answered by the user (`question.answer`) or a parent agent (`agent.answer`). The `Permission` question variant, `PermissionChoice`, and the TUI `y/a/n` prompt are deleted.
- **Clients:** access mode is always visible in the TUI status line, toggled by one key/command; the sidebar shows threads waiting on a form question.

### Git scope (user decision, 2026-12-17)

viz does **no Git review**: no `git.status`/`git.diff` RPCs, no `viz repo status`/`diff`, no changes/diff inspector in any client. Git is used only for: the main repo root that groups threads into projects, managed worktrees (create/remove, startup orphan sweep, fork into a worktree), branch listing for choosing a worktree branch, worktree listing, and the best-effort bot-home auto-commit. Edit diffs shown in the transcript come from ACP tool calls, not Git, and stay.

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

Actual = raw `src/` lines (comments included) on `slim/v5` after W3. Budgets were revised upward deliberately as features were added (usage limits, ACP permissions, worktrees + fork, Kitty images/mouse, typed provider parsers); accept them unless a review finds concepts to delete. **`viz-tui` has no size budget** (user decision, 2026-12-16): it is the daily driver and grows with features; reviews still flag duplication and needless layers.

| Crate | Pre-v5 | Original target | **Actual / revised** | Owns |
|---|---:|---:|---:|---|
| `viz-protocol` | 6.2k | ~1.4k | **2.4k** | IDs, domain types, JSON RPCs, push events |
| `viz-config` | 2.1k | ~0.9k | **1.1k** | `ConfigRoot`/`StateRoot`, `config.toml`, `Secret::{File, Env}`, endpoints |
| `viz-rpc` | 1.5k | ~0.6k | **1.2k** | `[u32 len][json]` framing, Unix + tailnet `whois` |
| `viz-git` | 3.7k | ~1.5k | **1.3k** | Repo root, worktrees, branches, bot-home auto-commit via `git` CLI (no status/diff) |
| `viz-acp` | 12.4k | ~3.0k | **3.0k** | ACP subprocess supervision, `HarnessEvent`, tool classification, permissions |
| `viz-server` | 32.2k | ~4.5k | **9.0k raw / ~8.2k code** | SQLite store, thread actors, subagents/peers, worktrees+fork, bots, usage service |
| `viz-client` | 9.2k | ~2.5k | **4.5k** | Per-env connections, `Workspace`, drafts, turns/presentation, forms, commands, `@`, themes, brands |
| `viz-tui` | 7.1k | ~2.5k | **5.7k (no budget)** | Fullscreen Ratatui client (Vim-style navigation, plain composer + `$EDITOR`, mouse, Kitty images) |
| `viz-desktop` | 33.9k | ~8.0k | **0 (W4)** | Direct Rune + `rune-kit-core` tabbed desktop (design target ~7.5k) |
| `viz` (binary) | 4.0k | ~1.8k | **1.8k** | CLI, daemon launch, TUI entrypoint, `tests/arch.rs`, `tests/e2e/` |


---

## 4. Execution Waves

| Wave | State | Scope |
|---|---|---|
| **W0 · Reset spec** | ✅ | Rewrite `AGENTS.md` + `PLAN.md`; clean abandoned W2 branches |
| **W1 · Protocol, RPC & crate consolidation** | ✅ | Consolidate 13 → 10 crates; JSON RPCs + 6 events over `LengthDelimitedCodec`; keep `tailnet.rs`, delete `mux.rs`/`postcard`; slim `viz-git`/`viz-config`. Downstream crates (`viz-acp`, `viz-server`, `viz-client`, `viz-tui`, `viz-desktop`, `viz`) intentionally left broken until their wave rewrites them |
| **W2 · Fresh `viz-acp`, slim `viz-git`, fresh `viz-server`** | ✅ | Direct `HarnessEvent` ACP (dsh tool classification, full ACP permissions); git-derived repos; 6-table SQLite with compile-time-checked `sqlx::query!` (+ `arch.rs` guard); thread actors, subagents/peer delegation, worktrees + fork, bots/Discord/timers, usage service, `rmcp` MCP; black-box test suites |
| **W3 · Thin `viz-client`, CLI & fullscreen `viz-tui`** | ✅ | `WorkspaceClient` + drafts + `@`/`/` + base16 themes + brand icons; slim `viz` CLI (`--json`, `--on <env>`, `viz usage`, `viz mcp`); TUI with Vim-style navigation, plain composer + Ctrl+G `$EDITOR`, mouse/drag-select/OSC52, Kitty images; PTY smoke tests |
| **Ship · release server + CLI + TUI on `main`** | ✅ | Remove the broken pre-v5 desktop from the build (keep `crates/viz-desktop/{icons/files,AGENTS.md}`), full `just verify` + `just build`, sandbox smoke test, clear error on a pre-v5 state dir (the user wipes old state; no migration), dynamic shell completions (incl. Nushell), deflaked PTY/lag tests; merge `slim/v5` → `main`, user deploys via `vidhanix` and wipes old `~/.local/state/viz` (old sessions are discarded; the daemon refuses a pre-v5 DB with an actionable message) |
| **W3.5 · `viz-tui` rewrite** | next | User decision (2026-12-16/17): scrap the current `viz-tui` and rewrite from scratch per [docs/evals/tui-design.md](docs/evals/tui-design.md). OpenCode-inspired: fuzzy command palette (Ctrl+P) for most actions, slash commands only where idiomatic; one typed keymap table drives dispatch, palette hints and a unified keybinds help window; thread tabs; collapsible sidebar (environments → projects → threads → subagents, bots); status line (model, thinking, access mode with toggle, context/usage, live harness); full GFM markdown incl. tables + syntax highlighting; Shift+Enter via keyboard enhancement; inline failed-turn errors; no fluff text. **Feature parity with the desktop's core functionality** (threads, subagents (viewed, messaged and cancelled; agents spawn them, not the UI), bots, timers, environments/peers, worktrees/fork, search, usage, attachments, settings, access, forms) — no Git status/diff views anywhere (removed 2026-12-17); Git is only worktrees and branch choice. **Every shipped feature is complete — no stubs or placeholder views;** anything without server/client support is either added in its slice or cut explicitly. 4–6 vertical slices with PTY tests; visual shell gets a 2-variant bake-off |
| **W4 · Direct Rune `viz-desktop`** | after W3.5 | Start fresh from `main`: re-add `crates/viz-desktop` (only `icons/files/` + `AGENTS.md` remain) to the workspace and `viz desktop` to the CLI, re-add Rune + GUI runtime libs. Follow `docs/evals/desktop-design.md`: step 0 spine, then slice 1 (tabs + sidebar + timeline) as a **2-variant bake-off** → Astra picks; then slice 2 composer + elicitation forms, slice 3 polish (usage popover, keymap, notifications, desktop entry + icon always shipped in the `viz` Nix package, no Home Manager toggle). Headless light/dark snapshots, `app-audit`, full `just verify` + `just build`. Cancelled first attempts are kept for reference only on branches `viz/w4-desktop-slice-1-variant-{a,b}` (unfinished WIP) |

## 5. Open Questions & Follow-ups

- **Usage limits are untested against real providers** (agents may not touch credentials). First real `viz usage` / TUI `/usage` run will show whether Claude/Codex/OpenCode/Antigravity shapes match; fix parsers from real output.
- **Discord bridge has no automated coverage** (chunking, reply filtering, delivery gating): no public seam and no mocking of Discord. Decide whether to add a small public seam or accept manual testing.
- **`thread.steer`** is still on the wire but always rejected (ACP v1 has no steer) — candidate for deletion.
- **Shell completions** are dynamic for all shells (`CompleteEnv`), with viz's own Nushell `EnvCompleter` (clap PR #5841 still unmerged — switch to upstream `clap_complete_nushell` once it lands). Per user request there are **no completion tests**.
- TUI Markdown block styling beyond code/headings/lists and rich compaction rows were deferred.
