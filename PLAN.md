# `viz` Architecture & Execution Plan (v4 — The Simplest Projection)

Baseline: `main` at `97dcbfa` (`PROTOCOL_VERSION = 55`).

This document is the governing redesign and execution plan for `viz`. It replaces the v3 plan (`S8.3+`, `C2–C6`) and abandons the unmerged S8.3 WIP (`db776ec`). Its organizing goal is to choose the **simplest projection of `viz`'s product ideas into code** so that race conditions, reconciliation loops, stale-reply glitches, and edge-case spirals become **impossible by construction** through clean data flow, strict ownership boundaries, and minimal state.

---

## 0. Product Goals & Core Philosophy

`viz` is a single-user workspace for:
- Running ACP coding harnesses (Claude, Codex, opencode, etc.) as ordered threads with mid-thread model/harness switching.
- Owning per-environment durable state in SQLite and federating across the owner's machines over their Tailscale tailnet (host `tailscaled`; no SSH).
- Running persistent, Git-backed, editable bots with a single home thread, Discord DM bridge, schedules, reminders, and worktree dreams.
- Exposing one typed operation vocabulary across RPC, CLI, completions, and MCP.
- Driving two thin frontends — a fullscreen Vim TUI and an OpenCode-Rune–style native Rune desktop app — from one headless client core and one shared base16 design palette.

**Guiding rules for this plan:**
1. **Delete copies instead of reconciling them.** Every bug spiral in `97dcbfa` came from maintaining two live copies of one fact (live vs. committed transcript, `ThreadState` vs. source rows, desktop shadow `Model` vs. `Core`, server drafts vs. local editor, config barriers vs. run queue, `deliveries` vs. durable receipts).
2. **Store facts by lifetime.** Immutable declarative config lives in `$XDG_CONFIG_HOME`; durable state lives in SQLite or Git under `$XDG_STATE_HOME`; ephemeral runtime observations travel as latest-wins presence and are never stored.
3. **Require a deletion story, not per-slice zero-net-line budgets.** Measure progress by whole representations and synchronization layers deleted, and by structural invariants proven — never by raw test count or micro-diff line targets.
4. **No compatibility shims; treat existing code as a prototype.** Reframe or delete flawed abstractions freely rather than layering workarounds on top. Change wire types, RPCs, CLI flags, and migrations directly — no backwards-compatibility shims, legacy state detectors, or temporary facade layers. Commit verified slices linearly with Conventional Commits recording rationale and alternatives. Never touch `~/.local/state/viz` or the live daemon (always use `scripts/sandbox`).

### Refactor Agent Stack

| Role | Model | Harness / Flags |
|---|---|---|
| **Main orchestrator** | Gemini 4 Neon (High) | `agy` (`gemini-4-neon`, `high`) |
| **Complex implementations** | Claude Opus 5.5 (High) | `claude` (`--harness claude --model opus --thinking high`) |
| **Focused implementations & sweeps** | DeepSeek V4.1 Flash (Max) | `dsh` (`--harness dsh --model '["opencode-go","deepseek-v4.1-flash"]' --thinking max`) |
| **Code & architecture review** | GPT-6.3 Astra (High) | `codex` (`--harness codex --model gpt-6.3-astra --thinking high`) |

---

## 1. Locked Architectural Decisions

These decisions are settled and binding across all waves:

| Topic | Locked Decision |
|---|---|
| **XDG / Nix immutability** | `$XDG_CONFIG_HOME/viz/` is strictly read-only (`ConfigRoot` in Rust; Nix/Home Manager–friendly). All mutable runtime state (SQLite, blobs, worktrees, bot Git repos, client drafts/outbox, prefs, logs) lives under `$XDG_STATE_HOME/viz/` (`StateRoot`). Delete `data_dir` (`$XDG_DATA_HOME`), `bot.create`/`viz bot new`, and inline secrets (`Secret::{File, Env}` only). Config reload = restart. |
| **Environment identity & handshake** | Each server database generates a persistent `EnvironmentId` UUID stored in SQLite. `Hello` returns a static descriptor (`protocol`, `environment_id`, `name`, `version`, `harnesses`, `bots`) — deleting `harnesses.list`, `bots.list`, and `environments.list` polling. |
| **Wire model** | **Rows + Scopes + Presence.** Clients sync typed `{id, rev, doc}` rows via SQL-predicate scopes (`Workspace`, `Thread(id)`, `Bot(handle)`) with max-`rev` merge and reply-after-rows ordering. Ephemeral observations (`Session`, `Platform`, `Notice`, streaming deltas) travel as latest-wins `Presence`. Deletes `ThreadState`, `ThreadSummary`, `ThreadChange`, `WorkspaceChange`, and bespoke projections. |
| **Wire framing & codec** | Length-prefixed typed frames `[u32 len][u8 kind][payload]`: `kind = 0` UTF-8 JSON (splicing SQLite `doc` JSON verbatim via `Box<RawValue>`, deleting `postcard` and `encoding.rs` hacks); `kind = 1` raw binary chunks (≤ 256 KiB) for blobs/files (zero base64 bloat, zero control-plane head-of-line blocking). Receipt digests hash a canonical domain struct, never wire bytes. |
| **Peer transport & federation** | Client-side federation: every process dials each configured environment directly. Local daemons over the 0600 Unix socket; remote daemons over plain TCP on the owner's tailnet (host `tailscaled`, WireGuard-encrypted, MagicDNS names, `endpoint = "tailnet://host[:port]"`). **Admission:** both ends call LocalAPI `whois` on the accepted/dialed socket and admit only a *distinct, untagged node owned by the same Tailscale user* (`TailnetIdentity::admit`, re-derived per connection, never cached) before any frame is exchanged. Daemons dial peers the same way for delegation; blob/file transfers use their own short-lived admitted connection. No SSH, no TLS, no Serve, no embedded node, no tailnet discovery. Deletes `ssh.rs`, `mux.rs`, `Caller::Link`, and gateway proxying. **Revisit** embedded `tailscale-rs` only after 1.0 *and* peer identity lookup lands, and only if viz must run where `tailscaled` cannot; admission sits behind one `accept → TailnetIdentity` seam so the swap touches nothing above `viz-rpc`. Rejected: mTLS (cert lifecycle for no gain over today's SSH trust model), Serve (HTTP-only identity), tailcat (owns keys/relays), Go `tsnet` (Go toolchain + second device per host). |
| **Drafts & submissions** | **Client-local only** in `$XDG_STATE_HOME/viz/client/client.sqlite` (`drafts`, `outbox`, `outbox_blobs` keyed by `EnvironmentId`) + content-addressed disk blobs (`client/blobs/<sha256>`). Shared by TUI and Desktop on the same machine. **Submit is an atomic local move** (`INSERT outbox` + `DELETE draft`): editor clears immediately; failed sends stay as visible Retry/Edit bubbles; stopped queued prompts stay in queue with an *Edit* action. Deletes server `drafts` table and all server-to-editor merge logic. Keep strict server request-digest validation. |
| **Client runtime** | Replace Elm `Core::update(Msg) -> Vec<Effect>` with a headless Tokio `WorkspaceActor` + per-environment `EnvActor`s inside `viz-client`. **Replies never mutate client state; only rows and presence do.** Ephemeral queries use view-owned latest-wins requests (`rune::Latest` / cancel-on-replace). |
| **Desktop availability during W3–W5** | Land W3 (wire + `viz-client` + CLI) and W4 (fullscreen TUI) cleanly on `main` first, parking `viz-desktop` as a minimal compiling stub until W5 rebuilds it — zero throwaway compatibility shims while keeping `just verify` and `nix build .#viz` green on `main`. |
| **Bot child results** | On `delegation_finished`, bot parents atomically commit `EntryData::TaskResult` (keyed by delegation ID) and enqueue a home continuation so the bot wakes up and reports back. Ordinary coding threads keep explicit `agent.wait` / `agent.show`. |
| **Remote bot editing & search** | Remote bot editing covers the bot's entire state repo (which holds no secrets) via owner-side conditional `repo` runs (`expected_digest`) serialized on the home FIFO. No continuous file-content streaming (reread on open, after home settlement, after edit, on reconnect). Interactive search fans out across all connected environments in parallel by default with owner filtering and visible offline indicators; CLI `--on` targets one environment. |

---

## 2. Target End-State Architecture

### 2.1 One-Page Data Flow

```text
~/.config/viz/ (ConfigRoot: immutable, Nix)     ~/.local/state/viz/ (StateRoot: mutable)
  config.toml ([server], [environments],          <env>/viz.sqlite, blobs/, worktrees/,
               [harnesses], [bots.<h>])           <env>/bots/<h>/ (git repo), .dreams/
  USER.md, avatars/, instructions/                client/client.sqlite, blobs/, desktop.json
                                                $XDG_RUNTIME_DIR/viz/rpc.sock

Frontend (Fullscreen TUI | OpenCode-Rune Desktop | CLI)
  │ reads:  Workspace { envs: BTreeMap<EnvName, Env> } + pure selectors in viz-client
  │ writes: dispatch(Intent) | outbox.submit(draft) | want(scopes)
  ▼
viz-client :: WorkspaceActor -> per-env EnvActor (Tokio, headless)
  │ Link machine (Connecting -> Live -> Offline(retry_at) | Incompatible)
  │ on Live: Hello -> static Descriptor; reconcile desired scopes; drain local outbox
  │ merges Rows (max-rev) & Presence -> notifies UI via Waker
  │
  │ Local: Unix socket (0600)  |  Remote: TCP over tailnet (tailnet://host:7650), whois-admitted at both ends
  ▼
Environment Daemon (viz-server)
  │ dispatch (operations!) -> authorize (tier + target) -> receipt check
  │   -> Writer txn: decide, write rows, record typed Dirty -> COMMIT @seq N
  │   -> Fan-out: per active scope, row upserts/deletes @N; wake live owners
  │   -> Write RPC reply ONLY AFTER flushing this connection's rows <= N
  │ Read RPCs & baseline materialization: concurrent WAL read pool (never BEGIN IMMEDIATE)
  │
  │ Live owners: thread supervisor (ACP), checkout owner (Git), platform owner (Discord),
  │              timer (reminders, schedules, dreams), delegation driver (scope subscriber)
  │   -> External effects outside txn -> fenced outcome txn -> same publication path
  │   -> Ephemeral observations -> Presence (latest-wins, never stored)
```

### 2.2 Strict XDG / Nix Filesystem Layout

Represent filesystem access in Rust types (`ConfigRoot` exposes read-only path lookups; `StateRoot` exposes writable operations) so writing to config is a compile-time error.

```text
$XDG_CONFIG_HOME/viz/                       # IMMUTABLE / READ-ONLY (Nix / Home Manager symlinks)
├── config.toml                             # [server] (+ optional [server.tailnet] listen/localapi),
│                                           # [environments.<name>] endpoint = "local" | "unix:/abs" | "tailnet://host[:port]",
│                                           # [harnesses.<id>],
│                                           # [bots.<handle>] (name, avatar, harness, model,
│                                           #   instructions, [discord] token/owner, [dream], [[schedule]])
├── USER.md                                 # Shared owner profile (read-only)
├── avatars/                                # Static bot avatars
└── bots/                                   # Optional owner-pinned base instruction Markdown files

$XDG_STATE_HOME/viz/                        # ALL MUTABLE STATE (or $STATE_DIRECTORY under systemd)
├── <env>/
│   ├── viz.sqlite                          # Authoritative environment SQLite DB (WAL, STRICT)
│   ├── blobs/sha256/<ab>/<hex>             # Content-addressed immutable blobs
│   ├── worktrees/<project>/<thread>/       # Managed thread worktrees
│   └── bots/
│       ├── <handle>/                       # Bot-owned Git repository (home thread cwd)
│       │   ├── SOUL.md                     # Mutable personality (seeded on first init if absent)
│       │   ├── MEMORY.md                   # Hard-budgeted curated memory
│       │   ├── DREAMS.md                   # Dream diary & conflict notes
│       │   ├── memory/YYYY-MM-DD.md        # Daily raw notes
│       │   ├── skills/<name>/SKILL.md      # On-demand skills
│       │   └── schedules.toml              # Optional bot-maintained schedules
│       └── .dreams/<handle>/<dream>/       # Managed dream worktrees
├── client/
│   ├── client.sqlite                       # Local drafts & durable outbox (shared by TUI & Desktop)
│   ├── blobs/sha256/<ab>/<hex>             # Content-addressed unsent attachment bytes
│   ├── desktop.json                        # Desktop UI preferences (rune::prefs::Prefs)
│   └── tui-history.jsonl                   # TUI prompt recall
└── logs/
```

- viz stores no Tailscale state: the host's `tailscaled` owns `/var/lib/tailscale`; `ConfigRoot` gains no auth keys.
- `Secret` accepts only `{ file = "..." }` and `{ env = "..." }` — never inline secrets (which would leak into `/nix/store`).
- A bot exists iff declared in `config.toml`; its state repo is initialized idempotently on daemon startup (`git init` + initial commit). Removing a bot from config preserves its state repo and surfaces it as "undeclared" rather than deleting memory.

### 2.3 Server Core & Collapsed SQLite Schema (~18 `STRICT` Tables)

Relational columns and partial unique indexes hold facts SQLite must relate, order, constrain, or guard through transitions. Externally supplied or whole-read structures are validated JSON columns (`CHECK (json_valid(...))`).

```sql
-- Identity & workspace
environment(id BLOB PRIMARY KEY, created_at INT NOT NULL)
projects(id BLOB UNIQUE NOT NULL, path TEXT PRIMARY KEY, name TEXT NOT NULL, rev INT NOT NULL)
threads(id BLOB PRIMARY KEY, rev INT NOT NULL, title TEXT NOT NULL, title_source TEXT NOT NULL,
        project TEXT REFERENCES projects(path) ON DELETE SET NULL, cwd TEXT NOT NULL,
        placement_json TEXT NOT NULL,             -- worktree, additional dirs
        desired_json TEXT NOT NULL,               -- harness, model, cross-segment desired options
        setup_failure_json TEXT,
        parent_env TEXT, parent BLOB,
        bot TEXT,                                 -- UNIQUE WHERE NOT NULL; CHECK free of project/parent
        archived INT NOT NULL, unread INT NOT NULL,
        created_at INT NOT NULL, updated_at INT NOT NULL, settled_at INT, last_input_at INT)
segments(id BLOB PRIMARY KEY, thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
         rev INT NOT NULL, harness TEXT NOT NULL, cwd TEXT NOT NULL,
         native_session TEXT,                     -- UNIQUE(harness, native_session) WHERE NOT NULL
         observed_json TEXT NOT NULL,             -- replaces 9 option/choice/thinking/command tables!
         opened_at INT NOT NULL, closed_at INT,   -- UNIQUE(thread) WHERE closed_at IS NULL
         seed_entry BLOB)
runs(seq INT PRIMARY KEY AUTOINCREMENT, id BLOB UNIQUE NOT NULL,
     thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE, rev INT NOT NULL,
     priority INT NOT NULL DEFAULT 0,             -- 1 for recovery continuations / context handoffs
     kind TEXT NOT NULL CHECK(kind IN ('prompt','configure','switch','handoff','compact','continue','repo','flush')),
     status TEXT NOT NULL CHECK(status IN ('queued','running','completed','failed','cancelled','interrupted')),
     segment BLOB,                                -- FK (segment, thread) -> segments(id, thread)
     cause_json TEXT NOT NULL, input_json TEXT NOT NULL, destination_json TEXT,
     delivery BLOB,                               -- FROZEN at claim; immutable by BEFORE UPDATE trigger
     accepted_json TEXT, stop_requested_at INT,
     outcome_json TEXT)                           -- end_entry, answer, error, failure, usage, checkpoint
-- Partial unique index: runs(thread) WHERE status = 'running'; trigger: terminal status is final

-- Transcript, requests & content reachability
entries(seq INT PRIMARY KEY AUTOINCREMENT, id BLOB UNIQUE NOT NULL,
        thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
        run BLOB, rev INT NOT NULL DEFAULT 0, kind TEXT NOT NULL,
        doc_json TEXT NOT NULL,                   -- ALWAYS bounded preview JSON for RawValue wire splice
        payload_blob TEXT REFERENCES blobs(digest), payload_bytes INT)
-- Partial index: entries(thread, seq) WHERE kind = 'compaction'
search_entries USING fts5(text)
requests(id BLOB PRIMARY KEY, thread BLOB NOT NULL REFERENCES threads(id) ON DELETE CASCADE,
         run BLOB NOT NULL, rev INT NOT NULL,
         state TEXT NOT NULL CHECK(state IN ('pending','answered','withdrawn')),
         body_json TEXT NOT NULL, answer_json TEXT, withdrawal TEXT,
         created_at INT NOT NULL, settled_at INT) -- replaces run_requests + 4 child tables
blobs(digest TEXT PRIMARY KEY, size INT NOT NULL, mime TEXT NOT NULL, created_at INT NOT NULL)
blob_refs(owner_kind TEXT NOT NULL CHECK(owner_kind IN ('entry','payload','run_input','run_artifact','outbound')),
          owner_id BLOB NOT NULL, digest TEXT NOT NULL REFERENCES blobs(digest),
          PRIMARY KEY (owner_kind, owner_id, digest))

-- Receipts, delegation & managed checkouts
receipts(namespace TEXT NOT NULL, key TEXT NOT NULL, digest BLOB NOT NULL,
         command TEXT NOT NULL, result_json TEXT NOT NULL, created_at INT NOT NULL,
         PRIMARY KEY (namespace, key))            -- NEVER cascaded on delete; pruned at 14 days
delegations(seq INT PRIMARY KEY AUTOINCREMENT, id BLOB UNIQUE NOT NULL,
            parent BLOB NOT NULL, child_env TEXT NOT NULL, child BLOB, rev INT NOT NULL,
            request_json TEXT NOT NULL, status TEXT NOT NULL, stop INT NOT NULL DEFAULT 0,
            outcome_json TEXT)
checkouts(path TEXT PRIMARY KEY, kind TEXT NOT NULL CHECK(kind IN ('worktree','dream')),
          thread BLOB, intent TEXT NOT NULL CHECK(intent IN ('placing','bound','removing')),
          branch TEXT NOT NULL, source TEXT NOT NULL)

-- Persistent bots & platforms
reminders(id BLOB PRIMARY KEY, bot TEXT NOT NULL, due INT NOT NULL, text TEXT NOT NULL,
          origin_json TEXT, state TEXT NOT NULL CHECK(state IN ('pending','fired','cancelled')),
          run BLOB UNIQUE)
schedule_firings(bot TEXT NOT NULL, source TEXT NOT NULL CHECK(source IN ('config','repo')),
                 name TEXT NOT NULL, scheduled INT NOT NULL,
                 kind TEXT NOT NULL CHECK(kind IN ('anchored','fired')), run BLOB UNIQUE,
                 PRIMARY KEY (bot, source, name, scheduled))
dreams(id BLOB PRIMARY KEY, bot TEXT NOT NULL, trigger TEXT NOT NULL, key TEXT NOT NULL,
       base TEXT NOT NULL, through_seq INT NOT NULL, thread BLOB UNIQUE, integration_run BLOB UNIQUE,
       UNIQUE(bot, trigger, key))                 -- NO stored state column; derived from facts!
inbound(platform TEXT NOT NULL, account TEXT NOT NULL, message TEXT NOT NULL,
        entry BLOB NOT NULL, run BLOB NOT NULL,
        PRIMARY KEY (platform, account, message))
outbound(seq INT PRIMARY KEY AUTOINCREMENT, id BLOB UNIQUE NOT NULL, bot TEXT NOT NULL,
         run BLOB, entry BLOB REFERENCES entries(id) ON DELETE SET NULL,
         dedup_key TEXT UNIQUE NOT NULL, destination_json TEXT NOT NULL, part INT NOT NULL,
         body_json TEXT NOT NULL,                 -- { text, blobs: [digest...] }
         nonce TEXT NOT NULL,
         state TEXT NOT NULL CHECK(state IN ('pending','sending','sent','uncertain','failed')),
         attempted_at INT, external_id TEXT, error TEXT)
reactions(entry BLOB NOT NULL REFERENCES entries(id) ON DELETE CASCADE,
          author TEXT NOT NULL CHECK(author IN ('owner','bot')), emoji TEXT NOT NULL,
          told_run BLOB, external_json TEXT,
          PRIMARY KEY (entry, author, emoji))
```

**Write path, WAL readers, and explicit `Dirty`:**
- One serialized writer task owns the SQLite write connection directly (removing the redundant nested Tokio runtime thread in `db.rs`).
- All read RPCs (`list_*`, `read_*`, `entries`, `search`, etc.) execute concurrently on the read-only WAL pool — never acquiring `BEGIN IMMEDIATE`.
- Subscription baselines acquire a sub-millisecond writer step to register the subscriber and pin a WAL read transaction snapshot at `baseline_rev`, then materialize and stream pages off-writer.
- **Delete `capture.rs` (494 LOC):** Every mutation passes through typed domain methods on `&mut Tx` that mark exact touched keys in a small typed `Dirty` struct (re-enabling SQLite savepoints, eliminating reverse-lookup SQL, and eliminating column-blind `UPDATE` wake storms). Before `COMMIT`, `Tx` reads touched rows for each matching scope and stamps one monotonic `commit_rev: u64`; after `COMMIT`, it broadcasts the ordered batch and wakes only the affected live owners.

### 2.4 Execution, ACP, Unified Revisioned Transcript & MCP

- **Single thread FIFO:** `SELECT * FROM runs WHERE thread = ? AND status = 'queued' ORDER BY priority DESC, seq ASC LIMIT 1`. `prompt` runs may carry atomic model/option changes applied before dispatch. Stop, steer, and permission answers bypass the queue as immediate controls.
- **Atomic launch admission:** `Placement::{Existing(ProjectId), Register(Path), Unattached(Path)}` resolves inside `LaunchThread`, removing the racy client-side `CreateProject`-before-launch sequence.
- **Frozen `runs.delivery` at claim:** The claim transaction binds or opens the `segment` (using a pure 5-way transition classifier: `reuse | switch_model_in_session | restart_and_resume | create_with_handoff | reject`), renders the exact delivery envelope (handoff seed bounded to 64 KiB using only `Compaction` entries with known `covered_through`, bot capsule/delta, prompt, attachment manifest), and writes it into `runs.delivery` (immutable by trigger).
  - *Recovery:* No dispatch evidence → run `delivery`. Confirmed v2 acceptance → continue. Ambiguous v2 on same binding → replay exact `runs.delivery` under original key. Ambiguous v1 or lost binding → record visible uncertainty and enqueue a `priority = 1` `continue` run (capped at `MAX_CONTINUATION_CHAIN = 3` in 5m; graceful shutdown resets counter). Committed stop always wins.
- **Storage-enforced execution fence:** Entry commits and run settlement require `WHERE id = ? AND status = 'running' AND segment = ?`.
- **Unified `(EntryId, seq, rev)` transcript (zero 75 ms SQLite fsyncs):**
  - The ACP adapter mints a stable `EntryId` when an item starts (prose, thought, tool call); tools update their own entry in place.
  - While streaming, `viz-acp::Normalizer` coalesces chunks at ~50 ms and emits ephemeral `Presence::EntryDelta { entry_id, rev, offset, chunk }` — **zero 75 ms SQLite fsyncs**.
  - At real durable boundaries (tool start/settle, 4 KiB prose segment done, ~2 s checkpoint, turn end), the **exact same `EntryId`** commits to SQLite `entries` with `rev += 1` and pre-computed bounded preview JSON (`doc_json`).
  - Clients hold one `EntryId`-keyed map with max-`rev` merge grouped into `Turn` blocks exposing `version` and `changed_from(since)`.
  - Deletes `viz-protocol/src/fold.rs`, `EntryData::ToolUpdate`, `LiveTurn`, `acp_partial`, `entries_prose`, `runs.published`, and all live-prefix splicing.
- **Decompose `viz-acp/src/session.rs` (2,824 LOC):** Split into four small owners: `Connection` (framing + process-group RAII), `BoundSession` (native ID, capabilities, observed snapshot), `TurnDriver` (prepared prompt, cancel/steer, normalized output), and `Normalizer` (tool patches, 50 ms coalescing).
- **Stateless segment-scoped MCP tokens:** Token = `HMAC(server_key, segment_id)`. Valid iff `segment_id` is still open in SQLite; run-scoped tools also require a running run in that segment. Both ACP-hosted MCP and `viz mcp` stdio verify the same derived check — zero lease table, automatic revocation on switch/handoff/restart.
- **Fork semantics:** Fork copies historical conversation `entries` up to a `seq` (using native ACP fork as an optimization when supported), never copying live runs, reminders, outbound obligations, or tool tokens.

### 2.5 Persistent Bots, Memory, Dreams & Discord

Decoupled from `runs.rs`/`runtime.rs` behind a narrow `BotHooks` trait (`prepare_context`, `before_settle`, `on_settled`):
- **Home FIFO serializes all repo writes:** Harness turns (`prompt`), operator local/remote file edits and reverts (`repo`), and dream integration (`repo`) all execute sequentially through the bot's home FIFO. `head`, `history`, and `bot.files.read` are strictly read-only (never calling `save()`).
- **Checked pre-settlement commits:** Before settling a home run, `before_settle` commits changed repo files as `Run <id>` and records `outcome.checkpoint = { commit: sha } | { failed: error }` (never swallowing failures).
- **Three-tier memory & prompt-cache stability:**
  1. *Budgeted capsule* rendered at segment start into `runs.delivery`: config `instructions` + config `USER.md` + `SOUL.md` (4 KiB cap) + `MEMORY.md` (2,200-char default cap with Hermes usage header `[MEMORY 61% — 1,342/2,200 chars]`) + compact `skills/` index. Later turns in the same segment append only changed parts when external `HEAD` or `USER.md` digest changed (preserving prompt caches).
  2. *Daily notes* (`memory/YYYY-MM-DD.md`) + *pre-compaction flush* (`kind = 'flush'` silent turn before `/compact` or soft context threshold).
  3. *Episodic FTS5 recall:* built-in `history.search` bot tool over `search_entries` scoped strictly to the bot's home thread (alongside `reply`, `react`, `remind`, `reminders.cancel`, and `attach`).
- **Schedules, Reminders & `NO_REPLY`:** Config `[[bots.<h>.schedule]]` + optional repo `schedules.toml` (namespaced by `source`), supporting `target = "isolated" | "home"` and skill references. Catch-up fires at most the latest missed slot within a Hermes grace window (`clamp(period / 2, 2m, 2h)`); first-seen is durably anchored via an `anchored` firing row. `NO_REPLY` (or empty output with no artifacts) suppresses outbound delivery. `reminders.origin_json` preserves the originating Discord DM.
- **Derived-state Dreams:** Worktrees under `<state>/<env>/bots/.dreams/<h>/<id>` are registered in `checkouts` *before* Git creation. State (`Preparing | Dreaming | DueToIntegrate | Integrated | Conflicted`) is derived purely from facts (child runs, `integration_run`, branch reachability, worktree existence) — crashes after integration always clean up on startup. Enforces a Wake Gate (defers if owner became active), Hermes 3-phase prompt (Light scan → REM `DREAMS.md` → Deep `MEMORY.md` promotion under budget), and owner-provenance rule.
- **Unified `outbound` & `attach` Artifacts:** `attach(path)` captures bytes into `blobs` + `blob_refs(owner_kind = 'run_artifact')`. Final answers, quote-replies, file-only answers, reminders, and failure notices all freeze into `outbound` parts pinning their blobs (`owner_kind = 'outbound'`). `deliver_next` awaits `connected()` **first**, then checks `NONCE_WINDOW` and stamps `attempted_at` right before sending; past the window it marks `uncertain` without auto-resending.
- **Derived `BotStatus`:** `idle | working | waiting | blocked | done-unread` (drives sidebar avatar rings and Discord typing).

### 2.6 Headless `viz-client` & Thin Frontends

**Headless `viz-client` (clean rewrite, ~4–5k LOC):**
- `Workspace { envs: BTreeMap<EnvName, Env> }` backed by one Tokio `EnvActor` per configured environment.
- Each `EnvActor` owns its connection/link machine, desired `Scope` set reconciliation, typed `Replica` (max-`rev` merge), `Presence` map, and local outbox drain. Above the `Env` boundary, cross-environment pointers are `Ref<T> = (EnvName, T)`.
- Local `client.sqlite`:
  ```sql
  drafts(env_id BLOB NOT NULL, target TEXT NOT NULL, doc_json TEXT NOT NULL, updated_at INT NOT NULL,
         PRIMARY KEY (env_id, target)) STRICT;
  outbox(key BLOB PRIMARY KEY, env_id BLOB NOT NULL, target TEXT NOT NULL,
         command_json TEXT NOT NULL, state TEXT NOT NULL, error TEXT, created_at INT NOT NULL) STRICT;
  outbox_blobs(key BLOB NOT NULL REFERENCES outbox(key) ON DELETE CASCADE,
               digest TEXT NOT NULL, PRIMARY KEY (key, digest)) STRICT;
  ```
  Attachment bytes live in `$XDG_STATE_HOME/viz/client/blobs/sha256/<ab>/<hex>`. Submitting executes `INSERT outbox` + `DELETE draft` in one transaction.
- Pure shared modules (zero I/O, proptest'd): `sidebar`, `turns`, `roster` (delegated rows + native presence), `bot_status`, `questions`, `ComposerDoc` (atomic `PromptRef` spans: unified `@` completion for everything — files, threads, bots, models — plus leading `/` commands), `CommandResolution::{Action, Interaction, Disabled(Reason)}`, `/model`, `/handoff`, `/compact`, `/bot`, `/dream`, and parallel all-environment search with partial-failure attribution.

**Fullscreen Vim `viz-tui` (clean rewrite, ~3k LOC):**
- Guarded alternate-screen `ratatui::Terminal` (restores on panic, suspend, and output failure).
- Bounded modal UX: **Normal** (`j/k`, `gg/G`, pane focus, search, commands), **Insert** (shared `ComposerDoc` + `$EDITOR` escape hatch), **Overlay** (pickers, questions, dialogs).
- Item-anchored virtual viewport `(EntryId, line_offset)` caching wrapped lines by `(EntryId, rev, width, theme)` using `viz-config` base16 roles.

**OpenCode-Rune–Style `viz-desktop` (app/state/timeline/composer rewrite, ~12–15k LOC):**
- Upgrade `anomalyco/rune` to latest `dev` (`46722b5ab`) + `rune-kit-core` (`syntax`, `markdown`, `mermaid`, `ansi-log`, `code-editor`), deleting ~3,500+ LOC of hand-rolled widgets/platform glue (`ansi.rs`, `platform.rs` + `unsafe ShellExecuteW`, `file_preview.rs`, `diff_card.rs`, `changes.rs`, `row.rs`, `combobox`, `keymap.rs`, `prefs.rs`) and 4 crate deps (`anstyle-parse`, `rfd`, `windows-sys`, `fontique`).
- Thin `Kernel`: dense `StateSlots`, 4-phase frame loop (`Ingest -> Derive -> React -> Persist`), pre-sorted `OverlayDispatcher`, unified `CommandRegistry`.
- Fine-grained reactivity: `Tracked<T>` + `Selector<T>` + `rune::region_with` isolation (`composer_dock` strictly outside `session-body`; sidebar keyed on structural version immune to streaming ticks; busy clocks in leaf `RetainedRegion`s), `Cx::provide(Provided<Theme>)`, `rune::Latest<T>` for ephemeral queries.
- OpenCode-Rune timeline & layout: multi-environment sidebar (environments → projects → threads, plus bots), tabs (`Thread | Launch | Bot`), `El::live_width` zero-commit pane drags, `virtual_rows_key_with` + `.whole_rows()` + recalled heights + settled-row stamp cache + Causal Adaptive Drip (`line_reveal`) + `col().h(0.0)` disclosures + sticky headers + follow + native `Markdown` (with proper `*_key` + `highlight_streaming`), `AnsiLog`, `CodeView`, `DiffView`, `Tree`, `CopyButton`, `Combobox`, `El::portal`, `El::key_layer`, declarative `rune::Keymap`, and `rune::memo::set_verify_mode` enabled in debug/test builds.

---

## 3. What Becomes Impossible by Construction

| Failure Class | Structural Guarantee |
|---|---|
| Late RPC reply mutates the wrong tab or environment | Replies never mutate client state; rows carry entity IDs inside per-env replicas |
| Watch replacement races & rollback bugs | No watches; desired scope sets + id-keyed max-`rev` rows |
| Live vs. committed transcript mismatch / frozen streaming prose | One `(EntryId, seq, rev)` identity; streaming deltas and committed upserts target the same item |
| 75 ms SQLite fsync & `ThreadState` broadcast storms | Streaming deltas flow over ephemeral `Presence`; explicit `Dirty` eliminates column-blind `UPDATE` wakes |
| Config change runs out of order with queued prompts | Single `(priority, seq)` FIFO on `runs`; model/option change + prompt is one atomic run |
| Retry sends mutated prompt/seed/bot context | `runs.delivery` frozen at claim and locked immutable by trigger |
| Duplicate launch after lost reply or thread deletion | Non-cascading 14-day `receipts` with strict canonical digest + local outbox key |
| Reprovisioned machine silently consuming stale launch | Client outbox keyed by DB-generated `EnvironmentId` verified in `Hello` |
| Draft clobbering or server-to-editor merge conflicts | Server never touches drafts; submit atomically moves draft to outbox |
| Tool token surviving harness/segment switch | Stateless `HMAC(server_key, segment_id)` valid only while segment is open |
| Concurrent bot repo writers or reads committing edits | All repo writes are `repo` runs in the home FIFO; `head`/`history`/`read` are pure reads |
| Bot modifying its own credentials or Discord owner | Trusted config lives in read-only `$XDG_CONFIG_HOME/viz` outside the bot's state repo |
| Leaked dream worktree after crash | Dream state derived from facts; worktree registered in `checkouts` before Git creation |
| Late Discord resend past nonce dedup window | `deliver_next` awaits `connected()` first, then checks `NONCE_WINDOW` & stamps `attempted_at` |
| Control frames starved by 20 MiB blob transfers | Blob/file bytes travel on their own short-lived admitted connection per transfer; the control connection carries JSON only |
| Frames sent to or accepted from a non-owner host | Mutual `whois` admission before the first frame; tagged, foreign-user, and same-node peers refused (`Refused(reason)` is terminal, `Unidentified` retries) |
| Half-open remote link after sleep or roaming | TCP keepalive + `TCP_USER_TIMEOUT` on tailnet sockets drive the link to `Offline(retry_at)` |
| Sandbox reachable from the tailnet or colliding with the real daemon | Sandboxes write no `[server.tailnet]`; multi-env sandboxes peer over `unix:` endpoints |

---

## 4. Ordered Execution Plan (Waves W0 → W6)

### Progress Tracker

Legend: ✅ landed on `main` and verified · ◐ in progress · — not started.

| Wave | State | Summary |
|---|---|---|
| **W0 · Ground rules, Rune bump & tailnet preflight** | ✅ | `PLAN.md` committed; `db776ec` left on its branch; Rune at `bb122fe2c` + `rune-kit-core` (`7ac5fe1`); vortex/voyager untagged, same user, non-root `whois` OK |
| **W1 · Strict XDG/Nix, static `Hello` & tailnet transport** | ✅ | `ConfigRoot`/`StateRoot`, config-declared envs & bots, `Secret::{File, Env}`, `EnvironmentId`, static `Hello`, `Endpoint::{Local, Unix, Tailnet}` + `whois` admission replacing SSH |
| **W2 · Server collapse, FIFO, transcript & bots** | ◐ | ~18-table schema, `receipts`, single FIFO, frozen `delivery`, `Dirty` on `Tx`, WAL reads, `viz-acp` split, unified `EntryId` + `Presence`, complete `BotHooks`/dreams/`outbound`/`attach` |
| **W3 · Wire cut & clean-slate `viz-client`** | — | Rows + Scopes + `Presence`, JSON+binary frames, direct tailnet dial + per-transfer bulk connections, Tokio `WorkspaceActor`/`EnvActor`, local outbox, `ComposerDoc`, commands, CLI port |
| **W4 · Clean-slate fullscreen Vim `viz-tui`** | — | Guarded alternate-screen Ratatui over `viz-client` (lands with W3 on `main`; `viz-desktop` parked as minimal stub until W5) |
| **W5 · OpenCode-Rune `viz-desktop` rewrite** | — | `Kernel` + `Tracked`/`Selector`/`region_with` + `rune-kit-core` widgets, OpenCode-Rune timeline/sidebar/tabs/composer/review/bot pages |
| **W6 · Measure, split tests & finalize docs** | — | Profile writer/reconnect/streaming/scroll, split `acp_smoke.rs`, refresh `AGENTS.md` |

---

### W0 — Ground Rules, Rune Bump & Tailnet Preflight
- **Work:**
  1. Commit this `PLAN.md` to `main` and retire `db776ec` (keep only its two-owner collision scenarios as reference for W3 tests).
  2. Tailnet preflight (read-only, on each host): `tailscale status --json` shows `Self.Tags` empty and every viz host under the same user; `tailscale whois --json` on a peer IP and on the host's own IP succeeds as the non-root viz user. (Checked on vortex 2026-12-14: untagged; vortex/voyager/vega share one user; shared-in devices are other users and will be refused.) If any host enrolls tagged, swap the admission rule for an app-capability grant (`<domain>/cap/viz` in `whois` `CapMap`) before W1 — swap, not add.
  3. Bump `anomalyco/rune` in `Cargo.toml`/`Cargo.lock` to latest `dev` (`46722b5ab`), switch `viz-desktop` to `rune-kit-core` (`default-features = false, features = ["syntax", "markdown", "mermaid", "ansi-log", "code-editor"]`), drop obsolete `accesskit_*` patches, add required `wgpu`/`naga` patches, and verify `just verify` + `nix build .#viz`.
- **Deletes:** `db776ec` path, obsolete Cargo patches.
- **Exit invariant:** Tailnet admission rule confirmed; workspace compiles and verifies cleanly against latest Rune `dev`.

### W1 — Strict XDG / Nix & Persistent Environment Identity
- **Work:**
  1. Introduce `ConfigRoot` (read-only) and `StateRoot` (writable) in `viz-config/src/paths.rs`. Enforce `Secret::{File, Env}` only (reject inline secrets).
  2. Move `[environments.<name>]` and `[bots.<handle>]` (identity, defaults, `[discord]`, `[dream]`, `[[schedule]]`) into `config.toml`; read `USER.md`, avatars, and optional base instructions from `ConfigRoot`. Initialize bot Git repos idempotently under `<state>/<env>/bots/<handle>/` at startup; surface removed bots' repos as "undeclared".
  3. Add SQLite `environment(id, created_at)` table generating a persistent `EnvironmentId` UUID per database; return static `Hello { protocol, environment_id, name, version, harnesses, bots }` on handshake.
  4. **Transport swap** (here because W1 already redefines `[environments]`; defining it with SSH fields would be throwaway): `Endpoint::{Local, Unix(AbsolutePath), Tailnet(TailnetAddr)}` parsed from one `endpoint` string; optional `[server.tailnet] { listen = "[::]:7650", localapi = "/var/run/tailscale/tailscaled.sock" }`. New `viz-rpc/src/tailnet.rs`: hyper LocalAPI `whois` client over the Unix socket (canonicalize IPv4-mapped addresses first), pure `TailnetIdentity::admit(&own) -> Result<(), Refusal::{Unidentified, SameNode, Tagged, OtherUser}>`, accept/dial with keepalive + `TCP_USER_TIMEOUT` via `socket2`. A refused caller gets one `{"refused": reason}` frame and is closed; the frame parser never sees its bytes. Link machine gains terminal `Refused(reason)` beside `Incompatible`. `PeerLink`'s existing mux runs over the TCP stream until W3 deletes it.
- **Deletes:** `Paths::data_dir` (`$XDG_DATA_HOME`), `bot.create` / `viz bot new`, `bot.toml` inside bot repos, inline `Secret`, `harnesses.list` / `bots.list` / `environments.list` polling, `viz-rpc/src/ssh.rs`, `SshEndpoint` + the five SSH `ResolveEndpointError` variants, `[client.server] ssh`/`remote_socket`, `[server.peers]` (folded into `[environments]`), `Error::Ssh`, `viz-rpc/src/ssh_forward.py`, the `fake_ssh` test fixture.
- **Proofs:** Read-only Nix-symlinked `ConfigRoot` test (every daemon/bot write confined to `StateRoot`); removed bot preserves state repo as undeclared; reprovisioned DB generates distinct `EnvironmentId`; proptest that `admit` accepts exactly distinct, untagged, same-user pairs; fixture-LocalAPI E2E (`listen = "127.0.0.1:0"`): refused caller never reaches the frame parser, `Unidentified` retries while `OtherUser` is terminal `Refused`, delegation round-trips over a `tailnet://` endpoint.
- **Exit invariant:** Zero runtime writes to `$XDG_CONFIG_HOME`; trusted config is structurally unreachable from bot state repos.

### W2 — Server Storage Collapse, Single FIFO, Unified Transcript & Complete Bots
Land in clean, independently verified slices behind today's wire (until W2.6's small transcript bump):
1. **Receipts & blobs:** Replace `deliveries` with non-cascading 14-day `receipts` (canonical domain digest) and unify blob GC under `blob_refs`.
2. **Single FIFO & atomic launch:** Replace `thread_configurations`, `thread_configuration_changes`, `thread_preparations`, and `after_run` barriers with ordered `runs(priority, seq, kind)`; fold `Placement::Register` into `LaunchThread`.
3. **Frozen delivery & SQL fence:** Freeze `runs.delivery` at claim (immutable trigger), add explicit `Compaction.covered_through`, enforce `segment` match in SQL publish/settlement, replace `ThreadTools` startup-key token with stateless `HMAC(server_key, segment_id)`, decompose `viz-acp/src/session.rs` into `Connection` / `BoundSession` / `TurnDriver` / `Normalizer`.
4. **Schema collapse, WAL reads & typed `Dirty`:** Squash remaining over-normalized tables (`segments.observed`, `threads.desired`, `threads.placement`, `requests`, `delegations.request/outcome`); move `thread_work` & `thread_subagents` to in-memory `Presence`; move read RPCs to WAL readers and baseline snapshots off-writer; remove nested writer Tokio runtime; replace `capture.rs` (494 LOC) with explicit typed `Dirty` on `Tx`.
5. **Unified `(EntryId, seq, rev)` transcript:** Adapter-minted `EntryId`, in-place tool updates, ~50 ms coalesced `Presence::EntryDelta` streaming (zero 75 ms SQLite fsyncs!), durable boundary commits with pre-computed `doc_json`.
6. **Complete persistent bots (`BotHooks`):** Serialize all repo writes as home `repo` runs (pure read-only `head`/`history`/`bot.files.read`); checked `outcome.checkpoint`; hard-budgeted capsule + `history.search` FTS5 + `NO_REPLY` + pre-compaction flush + isolated cron + Hermes grace window + durable `anchored` schedule firing + `reminders.origin`; derived-state dreams with `checkouts` registration & Wake Gate; `attach` MCP artifacts + unified `outbound` with post-`connected()` `NONCE_WINDOW` check; bot-parent atomic `TaskResult` + home wake in `delegation_finished`.
- **Deletes:** `capture.rs` (494 LOC), `session_store.rs` (771 LOC), `prompts.rs` (274 LOC), 20+ child tables, `deliveries` cascade, `after_run` barriers, `thread_work`/`thread_subagents`, `viz-protocol/src/fold.rs`, `EntryData::ToolUpdate`, `LiveTurn`/`acp_partial` (~700 LOC), `entries_prose`, `runs.published`, `discord_*` tables, dream `state` column, implicit read-side `save()`.
- **Proofs:** Deleted-target receipt replay; crash at claim/send/accept replaying identical frozen bytes; queue simulation (random prompt/configure/switch/stop/steer/crash interleavings); stale segment MCP token rejection; `fold(final) == fold(pages + deltas + upserts)` proptest; bot `repo`-vs-home serialization, failed checkpoint visibility, post-integration dream crash cleanup, post-reconnect Discord nonce window → `uncertain`, file-only DM answer, and bot-parent child wakeup.
- **Exit invariant:** One row per fact; zero 75 ms fsync/wake storms; every recovery promise enforced by SQLite and tests.

### W3 + W4 — Wire Cut, Clean-Slate `viz-client`, CLI Port & Fullscreen Vim `viz-tui`
Develop on a feature branch and merge cleanly to `main` together (Option A: `viz-desktop` temporarily parked as a minimal compiling stub until W5 so `just verify` and `nix build .#viz` stay green with zero compatibility shims):
- **W3 (Wire + `viz-client` + CLI):**
  - Collections & scopes (`Workspace`, `Thread(id)`, `Bot(handle)`) + `Presence` + reply-after-rows ordering.
  - `[u32 len][u8 kind]` framing (JSON w/ `RawValue` + 256 KiB raw binary chunks).
  - Direct dial per environment over W1 endpoints, deleting `mux.rs`, link sessions, `Caller::Link`, and the gateway proxy; blob/file transfers on their own short-lived admitted connection (binary frames appear only there); delegation driver as a headless `Thread` scope subscriber (deleting 2 s batched `threads.wait`).
  - Clean-slate headless Tokio `viz-client`: `WorkspaceActor` + per-env `EnvActor`, `Ref<T>`, pure selectors (`sidebar`, `turns`, `roster`, `bot_status`, `questions`), `client.sqlite` local drafts + atomic outbox move, `ComposerDoc` (atomic `PromptRef` spans: unified `@` completion for everything — files, threads, bots, models — plus leading `/` commands), `CommandResolution::{Action, Interaction, Disabled}`, `/model`/`/handoff`/`/compact`/`/bot`/`/dream`, parallel all-env search. Port `viz` CLI.
- **W4 (Clean-slate `viz-tui`):**
  - Guarded alternate-screen Ratatui (~3k LOC): Normal/Insert/Overlay modes, item-anchored `(EntryId, line_offset)` virtual timeline, `ComposerDoc` pills, questions, unified roster, Git review, bot views, attachments, `$EDITOR` escape hatch, `viz-config` base16 colors.
- **Deletes:** `postcard` + `encoding.rs` dual-format hacks + `wire_types_write_every_field`, `ThreadState`/`ThreadSummary`/`ThreadChange`/`WorkspaceChange`, `broadcast.rs` bespoke projectors, server `drafts` table, `mux.rs` (432 LOC), `Caller::Link`, 2 s batched `threads.wait`, separate `^` and `&` completion triggers, old `viz-client` (`core.rs`, `session.rs`, `job.rs`, `draft/{lifecycle,store,submit}.rs`, `Switch`, parked drafts — ~7.7k LOC), old inline `viz-tui` (~7.2k LOC).
- **Proofs:** Generic `fold(baseline + stream) == fresh baseline` proptest over every collection; 20 MiB blob on its bulk connection while `stop`/permission answers flow on the control connection; two-server collision E2E (identical paths/handles/IDs: A saves while viewing B, B disconnects mid-page while A stays live, cross-env child navigation with zero redial, offline submit + edit + restart + retry); Ratatui scene snapshots + PTY E2E (streaming, questions, narrow width, suspend, panic/write-error restoration, quit).
- **Exit invariant:** Client state changes *only* via rows & presence; TUI and CLI are thin, bug-free projections over federated environments.

### W5 — OpenCode-Rune–Style `viz-desktop` Rewrite
- **Work:** Rebuild `viz-desktop` cleanly (~12–15k LOC) on `viz-client` + latest Rune `dev` + `rune-kit-core` (keeping `viz-config` base16 derivation, vendored filetype SVGs, and headless scene runner):
  1. Thin `Kernel` (`StateSlots`, 4-phase frame loop `Ingest -> Derive -> React -> Persist`, pre-sorted `OverlayDispatcher`, `CommandRegistry`), `Tracked<T>` + `Selector<T>` + `Cx::provide(Provided<Theme>)`.
  2. OpenCode-Rune layout: multi-environment sidebar (environments → projects → threads, plus bots with `BotStatus` rings), tabs (`Thread | Launch | Bot`), `El::live_width` zero-commit pane drags, `region_with` isolation (`composer_dock` outside `session-body`).
  3. Revision-driven virtual timeline: `virtual_rows_key_with`, `.whole_rows()`, recalled heights, settled-row stamp cache, Causal Adaptive Drip (`line_reveal`), `col().h(0.0)` disclosures, sticky headers, follow mode, native `Markdown` (proper `*_key` + `highlight_streaming`), `AnsiLog`, `CodeView`, `DiffView`, `CopyButton`.
  4. Shared `ComposerDoc` + `El::key_layer` pickers + `Combobox`, `rune::Latest<T>` for completion/search/previews, declarative `rune::Keymap`, `El::portal` popovers, `rune_kit::Tree` Git review, unified roster, full bot pages (files, history, schedules, reminders, dreams, connection & delivery status), attachments, `Tx::open_path`/`open_files`, `rune::prefs::Prefs` under `StateRoot`.
- **Deletes:** Old `state/` shadow model (4,993 LOC), `app/sync.rs` (845 LOC), old `timeline/` (8.6k LOC), `model_picker/` (1.6k LOC), redundant `ui/`/`platform.rs`/`keymap.rs`/`prefs.rs` (~3.5k LOC), 4 crate deps (`anstyle-parse`, `rfd`, `windows-sys`, `fontique`), and `unsafe { ShellExecuteW }`.
- **Proofs:** Light/dark headless scene snapshots (streaming, scrolled away from bottom, narrow/wide, offline environment, outbox failure bubble, roster, bot page), scripted follow/scroll/reconnect tests, `rune::memo::set_verify_mode` clean, Rune `scripts/app-audit` zero avoidable hits, full `just verify` + `nix build .#viz`.
- **Exit invariant:** Desktop holds zero domain state outside view-local state; TUI and Desktop agree identically on every workspace action.

### W6 — Measure, Split Tests & Finalize `AGENTS.md`
- **Work:**
  1. Benchmark writer latency on large directories, multi-environment reconnect, large-transcript streaming/scrolling, and concurrent blob transfer + cancellation; tighten any measured bottlenecks.
  2. Split `crates/viz/tests/acp_smoke.rs` (8,222 LOC) into focused workflow test modules and prune any tautological/obsolete tests.
  3. Update `AGENTS.md` (and crate `AGENTS.md` files) to document the exact final architecture, crate map, and mechanical invariants.
- **Exit invariant:** Every persistent store, live owner, and cache earns its keep under measurement; `AGENTS.md` matches reality 1:1.

---

## 5. Crate-by-Crate Disposition

| Crate | Disposition | Rough Target |
|---|---|---:|
| `viz-protocol` | Rewrite wire contracts (rows, scopes, presence, JSON+bytes framing); keep `operations!` macro & IDs | 6.3k → ~4k |
| `viz-rpc` | Replace `ssh.rs` with `tailnet.rs` (`whois` admission, W1); delete `mux.rs` & link sessions (W3); add frame kind | 1.8k → ~0.9k |
| `viz-server` | Refactor in W1–W2 (XDG, schema collapse, single FIFO, typed `Dirty`, `BotHooks`), replace publication in W3 | 32.5k → ~20k |
| `viz-acp` | Refactor: 4-owner split (`Connection`, `BoundSession`, `TurnDriver`, `Normalizer`); keep `tool.rs` | 12.2k → ~9k |
| `viz-transcript` | Rewrite fold as unified `EntryId` + `Turn` selector; keep `present.rs` and bounded `seed.rs` | 4.9k → ~2.5k |
| `viz-client` | **Rewrite from scratch** (Tokio `WorkspaceActor`/`EnvActor`, local outbox); keep pure leaf helpers | 11.6k → ~4.5k |
| `viz-tui` | **Rewrite from scratch** (fullscreen modal Ratatui) | 7.2k → ~3k |
| `viz-desktop` | **Rewrite app/state/timeline/composer** on latest Rune `dev` + `rune-kit-core`; keep base16 theme, SVGs, scene runner | 34.3k → ~14k |
| `viz-config` | Keep; add `ConfigRoot`/`StateRoot`, `[environments]`/`[bots]`, `Secret::{File, Env}`, `Endpoint::{Local, Unix, Tailnet}`, `[server.tailnet]` | ~2k |
| `viz-git`, `viz-platform`, `viz-draft-markdown` | Keep | — |
| `viz` (binary) | Keep; port CLI to new `viz-client`; split `acp_smoke.rs` | ~4k |
