# Viz Ground-Up UI/UX, Architecture & Tooling Overhaul Plan

A ground-up rewrite of both **Desktop (`src/desktop/`)** and **TUI (`src/screen/`)**, paired with targeted **backend simplifications** (bots as SQLite state, subscription display names, shared client view-models in `src/session/`), **first-class Blood scene/screenshot & mock-ACP tooling** (lifting demo and verification logic out of bash), **brand identity + Linux `.desktop` packaging**, and a **6.7× faster test loop**.

Modeled on OpenCode Desktop's visual and interaction craft (`~/Projects/opencode-ref/packages/desktop/`, documented in ~3,000 lines of state-by-state specs extracted from source) and built on **reusable components** and **Blood's built-in packages** (`pkg/ui`, `pkg/tui`, `pkg/motion`, `pkg/terminal`, `pkg/acp`).

> **Package boundary note:** `pkg/ui/`, `pkg/tui/`, and `pkg/motion/` are staged from the pinned Blood release (`blood-src` in `flake.nix` / `nix/viz.nix`) and are gitignored in Viz. Every phase below maximizes what Blood's staged packages already provide natively (`ui.kit`, `ui.Font`, `v.editor`, `v.text_field`, `ui.VList`, `ui.inspect`, `ui.app.Shell.fd`, `tui.VList`, `tui.kit`, `tui.TestApp`), while clearly separating any upstream toolkit gaps.

---

## Core Engineering Principles ("Shift Left" & Zero-WTF Rule)

Every agent and every wave in this overhaul MUST actively hunt for and **eliminate** "WTF-inducing" patterns rather than layering patches on top of them:

1. **Shift invariants left to the earliest layer:**
   - Encode states and invariants in Blood types (`enum`, refined types, linear handles, exhaustive `match`) rather than stringly-typed flags, parallel `Vec` indices, or ad-hoc `if` chains scattered across views.
   - Derive every presentation fact (subscription display names, semantic tool icons/verbs/diff counts, sidebar grouping, primary vs secondary Git CTA, bot summaries) **once** in pure `src/session/client/` functions—never special-cased separately in CLI, Desktop, and TUI.
   - Catch layout bugs, text overflow, clipping, overlaps, and focus traps **at `blood test` time** via `ui.audit_frame_panes`, `ui.lint_layout`, `tui.audit_frame`, and `tui.audit_focus` across all built-in scenes—never by eyeballing broken frames later.
2. **Audit & delete WTF patterns on sight:**
   - Before rewriting any module, list every ugly workaround, redundant cache/rebuild, bash glue script, hardcoded fallback, or duplicated state machine in it and redesign the data flow cleanly.
   - Known WTF patterns targeted for immediate deletion:
     - Idle 500ms full-window polling (`open.blood:178`) instead of `Shell.fd` eventfd/pipe wakeup.
     - Reparsing & re-lexing diffs on every draw frame (`review.blood:207`) and ASCII-guessed wrapping (`prose.blood:50`).
     - Hardcoding `.Terminal` for all tools and painting deletions green (`activity.blood:137-141`).
     - Startup-fixed `config.bots[i]` / `mail[i]` index coupling (`daemon.blood:179`, `desk.blood:308`) instead of runtime SQLite state + dynamic `BotSupervisor`.
     - Inline bash demo/tmux/mktemp scripts in `justfile` instead of pure Blood `preview` / `capture` + mock ACP server.
     - Light-mode `surface_raised == surface` (`theme.blood:86`) and full-window 52%-scrim modals for 2-second Effort/Mode choices.
     - Single-provider string hacks like `if q.provider is .Opencode { "OpenCode Go" }` in CLI (`command.blood:283`).
3. **Reuse Blood's standard library and staged packages first:** check `blood map --sig`, `pkg/ui/kit/`, `pkg/tui/kit/`, `pkg/motion/`, and `pkg/ui/inspect/` before writing any custom helper.

---

## 0. Current Audit & Key Findings

### Visual & Layout Misalignment (from `~/Projects/viz-screenshots/{dark,light}/`)

| Area | Current Viz Problem | OpenCode Craft Target |
|---|---|---|
| **Surfaces & Theme** | Near-identical greys + uniform 1pt borders everywhere. In light mode `surface_raised == surface` (`theme.blood:86`), making tiles/toggles/keycaps vanish. | Depth via surface layers (`bg_deep`, `bg_base`, `layer1`, `layer2`, `layer3`), translucent `hover`/`pressed`/`row_active`, and hairline `border`/`border_muted` derived cleanly from Base16. |
| **Typography** | No `line_height`, no `letter_spacing`, no `tabular_digits` on metrics/counts/timestamps; prose wrapped via ASCII-guessed `flow_runs`. | Leverage `ui.Font` (`line_height`, `trim_line_height`, `letter_spacing`, `tabular_digits: true`) with exact scale: `UI` 13/440/16, `UI_MED` 13/530/16, `UI_SMALL` 12/440/16, `MD` 14/440/22.4, `BUBBLE` 14/440/21, `MD_H` 17/15/14/14, `CODE` 13 mono/20. |
| **Shape & Grid** | Mixed radii (`4, 6, 6.5, 7, 8, 9, 10, 12`) and button heights (`24, 26, 28`). | Strict grid: `10pt` panes/composer/bubbles/modals, `6pt` rows/buttons/popovers, `4pt` keycaps/badges, `28pt` standard controls/rows, `48pt` header. |
| **Left Sidebar** | Bullet `•` on every idle row, harness mark + timestamp crowding every line, `Q 1 more` noise, ALL-CAPS `USAGE` / `RESETS` with raw lowercase names (`claude`, `codex`, `Go`, `agy Gemini`). | Clean `bg_deep` canvas; single-line `28pt` rows with edge truncation (2-line `47pt` only when elsewhere/worktree); status mark ONLY for running/waiting/failed/unread; dedicated Bots section; pretty **Limits** footer using actual subscription names (**Claude**, **Codex**, **OpenCode Go**, **Antigravity · Gemini**, **Antigravity · Claude/GPT**). |
| **Header** | Debug-toolbar clutter: raw cost text, sliders, branch, `(i)`, and macOS `⌘` glyph on Linux; zero tooltips. | Calm `48pt` bar: sidebar toggle, parent back arrow (subagents), repo `/` title, `…` overflow menu, compact `16pt` **Context Ring** (with token/cost popover), Git toggle (with dirty badge), Session toggle. Tooltips on every button, zero `⌘` on Linux. |
| **Reading Column** | Prose at `0`, tool text pushed to `36pt`, composer sticking out `-12pt`, and composer jumps width (`880pt → 720pt`) on first send. | Constant `696pt` reading column (`720pt` composer dock across both new & active threads—zero layout jump), clean left alignment, rhythm (`L=32`, `M=20`, `S=16`, `NOTICE=12`) with top-room ownership. |
| **Prompts & Markdown** | User prompts show raw `**bold**`/backticks; headings drop inline styles; no italics; blue quotes/bullets; wide code/tables clip. | User prompts render Markdown in a clear `layer2` (`layer1` pending) `10pt` bubble (max `570.5pt`); neutral quotes/bullets (accent blue strictly for links/focus/needs-you); italics + styled headings; horizontal scroll on wide code/tables; hover Copy/Wrap buttons with 0.15s→2s check tick. |
| **Tool & Activity Rows** | Every tool hardcodes `.Terminal` (`activity.blood:137`), shows boxed tile + green success pip, can print bare `"Run a command"`, and colours deletions **green** (`:141`). | Semantic Lucide icon per `viz.tool.Act` (`Run`, `Read`, `Write`, `Edit`, `Search`, `Find`, `List`, `Fetch`, `LookUp`, `Other`); quiet verb + target; no boxed tiles or idle green pips; `+N` green / `-M` **red**; collapsible tool groups with smooth fold. |
| **Right Sidebar (Session)** | Scattered layout, duplicate Plan card, `> More` hides basic actions, path stranded at bottom over empty void. | Clean sectioned inspector (`layer1` cards, hairline dividers): Status & Harness card, Context & Cost card, Active Work (Subagents, Background, Scheduled—hidden when empty), compact Actions group, copyable path footer. |
| **Right Sidebar (Git)** | Box-inside-box-inside-box borders; 4 equal-weight buttons (`Commit`, `Push/Pull`, `Land`, `PR`) stacked above duplicate blue `Commit 2 files`; reparses/re-highlights every frame; raw row click quotes instead of selecting. | Borderless sliding source switcher (`Branch | Uncommitted | Thread | Turn`); file tree beside full-bleed diff when wide (`≥680pt`), toggleable when narrow; memoized syntax + `diff_ink` line/word washes + collapsed unchanged context; gutter quote button; **one** primary smart CTA + secondary overflow menu. |
| **Composer & Pickers** | Dropped mouse events (no click/drag/double-click), invisible keyboard selection, missing `Ctrl+X`/Up-Down/blink/scroll; effort/mode open full-window modals with 52% scrim; picker backdrop ignores outside clicks. | Native editing/selection/mouse support (evaluating `v.editor`/`SharedDocument` + `TextField` primitives), optimistic clear-on-send; anchored `0.12s` popovers (`0.96→1.0`) above composer pills for Effort/Mode/Worktree/Machine/Repo; modal + scrim reserved for `Ctrl+K` palette and large searchable pickers. |
| **Idle Jank & Latency** | Up to 500ms click/reply latency (inbox not wired to `Shell.fd`, 500ms idle `.Tick` rebuilds entire window twice/sec); no cursors; toasts never expire; conversation doesn't stick to bottom or offer "Jump to latest". | Instant `eventfd`/pipe wakeup via `ui.app.Shell.fd`; idle rebuilds eliminated; per-element cursors; `ui.kit.ToastQueue` with 4–5s auto-expiry; stick-to-bottom + "Jump to latest" pill + `ui.VList`. |

### Blood Built-In Capabilities to Reuse (Do Not Reinvent)

- **`pkg/ui` & `pkg/motion`:**
  - Typography: `ui.Font { line_height, trim_line_height, letter_spacing, tabular_digits }`.
  - Input & Editing: `v.text_field` (`ui.TextField` with undo/selection/clipboard/mouse), `v.editor` (`ui.SharedDocument` multiline editor), `ui.text.edit_core`.
  - Layout & Performance: `v.list` (`ui.VList`), `v.col_rev`/`v.row_rev` (container memoization), `v.vp()` (read size without resize-rebuild flag), `v.paint_rect`.
  - Motion: `ui.Style { animate, transition, fade_enter, fade_exit, enter_dy, scale, anchor_x, anchor_y }`, `v.spring`, `v.spring_size`, `v.shared`, `motion` tokens (zero-bounce, reduced-motion aware).
  - Widgets (`ui.kit`): `popover`, `tooltip` (delay + warm cooldown state machine), `toast` (bounded FIFO queue + TTL + hover pause), `tabs`, `segments_choice`, `rolling_number` (odometer), `menu`, `dialog`, `drawer`, `accordion`, `skeleton`, `progress`.
  - Runtime & Audits: `ui.app.Shell.fd` (instant wake from background threads), `ui.inspect` (`audit_frame_panes`, `lint_layout`, `FakeShell`, `OutlineText`, `Tape`).
- **`pkg/tui` & `pkg/terminal`:**
  - `tui.VList` (with built-in `follow_tail`), `tui.TextInputState` (`ui.doc`-backed), `tui.kit` (`panel`, `card`, `status_bar`, `key_hints`, `tabs`, `modal`, `confirm_dialog`, `toast`, `table`), `tui.TestApp`, `tui.audit_frame`, `tui.audit_focus`, `terminal.WakeChannel`, `ui.tokens` (`wrap_break_with`, `fit_with`).

---

## 1. Test Loop & Developer Velocity (Wave 0 — Do First!)

Investigated and benchmarked by Claude Opus 5.6 (thread 152) in an isolated copy. Current warm `just test` takes **130.6s** (1.2 of 12 cores used); full warm `just gate` takes **~205s** (~290s cold).

### Verified Root Causes & Measured Gains

| Bottleneck | Today | Fix | Result |
|---|---|---|---|
| **Flaky wait under load** | `src/daemon/stories/background_tests.blood:326` waits 4s (`200 × 20ms`), fails 2/3 runs at width 8 and 2/2 at width 12. | Increase wait budget to 1,500 tries (30s ceiling; still returns immediately on success). | 5/5 pass at 8-wide & 12-wide. |
| **Unoptimized `-O0` test builds** | `just test` runs dev mode; 3 big fault sweeps take 45.5s. | Use `blood test --release` in `just test` (keep a dev pass in `gate-deep`). | **130.6s → 58.4s** warm (9.4s for the 3 sweeps). |
| **Serial `HostEffectful` seeds** | Blood runs all 88 seeded tests width-1 because in-memory SQLite is FFI (`selected_test_exec.blood:1294`). | Loop the 8 seeds inside plain tests and split the 3 giant sweeps (keeping seeded variants for `just seeds`), and file upstream Blood ask to batch `HostEffectful` seeds. | **58.4s → 19.6s** warm (**6.7× faster**), **30–33s** after an edit! |
| **Slow `just structure`** | `blood map src --deps` takes 16.6s of 17.0s (uncached). | Replace with a fast Blood/script import-cycle check (or run concurrently). | **17.0s → <1s**. |
| **Slow inner-loop invocation** | `blood test viz -k "..."` takes 17.6–19.2s after an edit (`select` 9.1s). | Target file or exact test name (`blood test src/.../foo_tests.blood -k "..."`). | **17.6s → 9.0s** (document in `AGENTS.md`). |
| **Redundant `build` + 10.7s daemon story** | `just gate` builds `viz` twice; `serve_tests.blood` runs 40 sequential start/stop rounds + 1.5s wait. | Deduplicate `build` in `gate`; split the sequential real-daemon story into parallel tests. | Cuts another ~10s off gate & raises test parallelism floor. |

**Deliverables (Wave 0):**
- [ ] Widen `background_tests.blood:326` retry limit.
- [ ] Switch `just test` to `--release` (keep dev test check in `gate-deep`).
- [ ] Parallelize the 88 seeded tests / 3 giant fault sweeps while preserving `just seeds --seeds 50`.
- [ ] Speed up `check-dag` in `justfile`, deduplicate `build` in `gate`, and split `serve_tests.blood`.
- [ ] Document the fast file-targeted `blood test` command in `AGENTS.md`.

---

## 2. Backend Simplifications & Domain Cleanup (Wave 1)

Clean backend models so both Desktop and TUI become thin, declarative views over `src/session/` with zero duplicated formatting or config gymnastics.

### 2.1 Usage Limits — Real Subscription Names (`src/usage/`, `src/session/`, `src/command/`)
- Add `Provider.display_name(p: Provider) -> str`:
  - `.Claude` → `"Claude"`
  - `.Codex` → `"Codex"`
  - `.Opencode` → `"OpenCode Go"`
  - `.Agy` → `"Antigravity"`
- Update `Quota.label(q: Quota) -> str` to use real subscription names everywhere:
  - Un-grouped: `"Claude"`, `"Codex"`, `"OpenCode Go"`, `"Antigravity"`.
  - Grouped (e.g. Antigravity model pools): `"Antigravity · Gemini"`, `"Antigravity · Claude/GPT"`.
- Remove the special-case `if q.provider is .Opencode { "OpenCode Go" }` hack in `src/command/command.blood:283` so CLI, Desktop, and TUI all render the exact same canonical names.
- Add a clean `viz.session.client.UsageRow` view-model (provider, brand mark, display label, meters with label/`percent`/`tone`/`reset_text`, stale indicator) shared by Desktop and TUI.

### 2.2 Bots as Runtime State (SQLite instead of static `config.toml`)
Move bot definitions out of static `config.toml` into persistent daemon state so bots can be created, customized, scheduled, connected to Discord, and deleted live from CLI, Desktop, and TUI without restarting the daemon or editing TOML.

- **SQLite Migration (v20 `bots` in `src/store/schema.blood` & `src/store/bots.blood`):**
  ```sql
  CREATE TABLE bots (
      name         TEXT PRIMARY KEY,
      harness      TEXT NOT NULL,
      instructions TEXT NOT NULL DEFAULT '',
      discord      TEXT,          -- JSON: { token_ref (file/env), users, channels, gateway, api }
      enabled      INTEGER NOT NULL DEFAULT 1,
      created_at   INTEGER NOT NULL,
      updated_at   INTEGER NOT NULL
  ) STRICT;
  ```
  - Secrets remain referenced by file path or env var name (`SecretRef`), or stored with `0600` file permissions under `$VIZ_DIR/bots/<name>/`; protocol list responses redact raw tokens (`has_token: bool`, `token_source: str`).
  - Bot repeating schedules live directly in the existing `timers` table (`repeat` cron entries on the bot's thread), so they can be added/edited/cancelled live via existing timer commands & UI!
  - **Config migration:** on startup, any legacy `[bots.*]` entries still in `config.toml` are imported once into SQLite if not already present (logging a deprecation note), and `config.toml` no longer requires `[bots.*]`.
- **Dynamic Runtime Supervisor (`src/daemon/bots.blood`, `src/daemon/daemon.blood`, `src/daemon/desk.blood`):**
  - Replace the startup-fixed `Connect { bot: u64 }` duties and `mail: Vec<Channel>` array with a dynamic `BotSupervisor` (`Map<BotName, ConnectorHandle>`) capable of starting, restarting (on Discord config change), and stopping a bot's Discord connector at runtime.
  - Create/update/delete bot home directories (`$VIZ_DIR/bots/<name>/{AGENTS.md,CLAUDE.md}`) and bot threads dynamically on mutation.
  - Maintain `Workspace.on_discord` dynamically as bots connect/disconnect.
- **Protocol & Workspace API (`src/protocol/`, `src/workspace/`):**
  - Requests: `Bots` (list), `CreateBot { spec }`, `UpdateBot { name, patch }`, `DeleteBot { name, delete_thread }`.
  - Updates: `Update.Bots { bots }` broadcast over SSE so Desktop and TUI stay immediately in sync.
- **CLI (`src/command/`):**
  - `viz bots` (list bots, harness, Discord status, schedule count)
  - `viz bot new <name> [--harness H] [--instructions TEXT | --instructions-file PATH] [--discord-token-file PATH --discord-user ID... --discord-channel ID...]`
  - `viz bot edit <name> [--harness H] [--instructions ...] [--enable | --disable] ...`
  - `viz bot delete <name> [--keep-thread]`
  - `viz bot schedule <name> <cron> <prompt>` / `viz forget <timer-id>`

### 2.3 Shared Client View-Models (`src/session/client/`)
Enrich `src/session/client/` so Desktop and TUI share identical domain presentation logic:
- **Tool formatting (`tool.blood`):** map every `viz.tool.Act` variant to a semantic `ToolIcon` (`Terminal`, `FileRead`, `FileWrite`, `FileEdit`, `Search`, `Find`, `Folder`, `Globe`, `Other`), quiet `verb` + `target` (never bare `"Run a command"`), and structured diff summary (`files`, `added`, `removed` kept separate so additions paint green and deletions paint red).
- **Thread & Sidebar grouping (`sidebar.blood`):** cleanly separate **Needs you**, **Working**, **Bots**, and **Recent**; mark unread/attention/working/failed accurately without idle noise.
- **Review & Session facts (`review.blood`, `sidebar.blood`):** compute primary next-step CTA vs secondary actions cleanly for both Desktop and TUI.

### 2.4 Brand Identity & Linux `.desktop` Packaging
- [x] Cute minimal SVG cat face with closed happy eyes: [assets/viz.svg](file:///home/vidhanio/Projects/viz/assets/viz.svg) (app icon) & [assets/viz-mark.svg](file:///home/vidhanio/Projects/viz/assets/viz-mark.svg) (standalone mark).
- [x] Desktop launcher [assets/viz.desktop](file:///home/vidhanio/Projects/viz/assets/viz.desktop) wired into [nix/viz.nix](file:///home/vidhanio/Projects/viz/nix/viz.nix) (`share/applications/viz.desktop` + `share/icons/hicolor/scalable/apps/viz.svg`).
- [ ] Embed `viz-mark.svg` (rendered via `just brands`) into `src/desktop/` for the sidebar brand and new-thread welcome state.
- [ ] Recreate the happy-eyes cat face as a themed `18×10` half-block (`▀▄█`) pixel-art component in `src/screen/` for the TUI empty state.

---

## 3. Built-In Scene Capture & Full-Fledged Mock ACP Server (Wave 2)

Lift demo setup, visual verification, and agent-driven UI testing completely out of fragile bash scripts into pure Blood.

### 3.1 Full-Fledged Mock ACP Server (`pkg/acp/script.blood` + `tools/fake-agent/`)
Upgrade `fake-agent` into a rich, reusable mock ACP server usable both in-process for fast tests and as a standalone executable:
- **Rich scenario directives & JSON scripts:**
  - Paced token streaming (realistic chunk cadence for testing follow/stick-to-bottom & streaming layout).
  - Thinking blocks, multi-step plans (both checklist & Markdown plans), every `viz.tool.Act` kind (`Run`, `Read`, `Write`, `Edit`, `Search`, `Find`, `List`, `Fetch`, `LookUp`) with real outputs and file diffs.
  - Subagent spawning/completion, background terminals/tools (running, elapsed, stoppable).
  - Interactive questions (single choice, multi choice, freeform, URL link) & permissions.
  - Context usage progression, compaction events (`180k → 12k`), cost/cache reporting, model/effort/mode catalogue with multiple options, slash commands, errors, retries, and cancellations.

### 3.2 Scenes & Captures (Desktop + TUI)
- **Shared scenes (`scenes/*.json`, read by `src/scene/`):** `Model`, `Review`, quotas, bots, questions, turns etc. as JSON; none are compiled in.
- `viz desktop|tui preview <SCENE.json|-> [--theme dark|light] [--size WxH]`
- `viz desktop|tui capture <SCENE.json|DIR|-> [OUT|-] [--theme dark|light] [--size WxH]`, and `--format png|txt|ansi` for the TUI
- **Canonical Scene Matrix (9 scenes × dark/light + narrow):**
  1. `empty` — new thread welcome (cute cat mark, constant-width composer, location pills)
  2. `conversation` — multi-turn Markdown (headings, bold/italic, inline code, syntax-highlighted code block, table, blockquote, user Markdown bubble, grouped & expanded tool calls, inline diffs with green `+` / red `-`, thinking, plan)
  3. `working` — streaming turn, working indicator, queued follow-up, running subagent & background work
  4. `session` — redesigned right Session inspector (status, harness, context bar/ring, costs, subagents, background, scheduled, actions)
  5. `git-review` — wide split (file tree + full-bleed diff) and narrow Git review with primary CTA & overflow menu
  6. `pickers` — Command Palette (`Ctrl+K`), anchored Effort/Mode popover, Model picker
  7. `limits-and-bots` — left sidebar with **Claude**, **Codex**, **OpenCode Go**, **Antigravity · Gemini**, **Antigravity · Claude/GPT** meters + Bots section + Bot create/edit modal
  8. `questions` — interactive question card in dock
  9. `narrow` — responsive `< 768pt` / narrow terminal layout
- **Automated Layout Audits in Tests:**
  - Desktop story tests step every scene through `ui.Scene` + `ui.FakeShell` and run `ui.audit_frame_panes` + `ui.lint_layout` (catching text overflow, clipping, overlaps, and canvas overflow automatically).
  - TUI story tests step every scene through `tui.TestApp` and run `tui.audit_frame` + `tui.audit_focus`.
- **Clean `justfile`:** slim `just desktop` / `just tui` recipes down to thin wrappers calling the Blood scene/mock-ACP runner.

---

## 4. Ground-Up Desktop Rewrite (`src/desktop/`) (Waves 3–5)

Re-architect `src/desktop/` into clean, maintainable, conventional Blood organized around reusable components and OpenCode's exact visual/interaction grammar.

### Target Module Structure (`src/desktop/`)

```text
src/desktop/
├── tokens.blood            # Surface hierarchy (bg_deep/bg_base/layer1-3), exact Base16 mapping (dark+light),
│                           # ui.Font scale (UI, UI_MED, UI_SMALL, MD, BUBBLE, MD_H, CODE + tabular_digits),
│                           # radii (10/6/4), spacing & rhythm constants (L=32, M=20, S=16, NOTICE=12)
├── components/
│   ├── button.blood        # Primary, Secondary, Ghost, Icon, Danger, Split buttons (28pt, tooltips, cursors)
│   ├── surface.blood       # Raised/floating/overlay cards, hairline dividers, section headers, badges, keycaps
│   ├── feedback.blood      # Copy-tick button (0.15s grow → 2s hold), spinner, context ring, progress bar, toast stack
│   ├── popover.blood       # Anchored popovers (Side::Top/Bottom, 0.12s, 0.96→1.0), scrim dismissal, keyboard nav
│   ├── list_row.blood      # Reusable 28pt/47pt sidebar/picker/tree row with edge truncation, hover wash, active fill
│   └── diff_view.blood     # Memoized syntax + diff_ink line/word diff renderer, collapsed context, gutter quote button
├── shell/
│   ├── open.blood          # Runner loop + Shell.fd eventfd/pipe instant inbox wakeup + idle-quiet tick scheduling
│   ├── layout.blood        # 3-pane responsive shell, breakpoints (<768 narrow), smooth spring sidebar/inspector toggle
│   ├── header.blood        # Calm 48pt header: toggle, back, repo/title, '…' menu, Context Ring + popover, Git/Session toggles
│   ├── sidebar.blood       # Clean bg_deep sidebar: cat mark, New thread, quiet rows, Bots section, pretty Limits footer
│   └── panes.blood         # Pane sizing, splitters with col-resize cursor & double-click reset
├── timeline/
│   ├── conversation.blood  # Virtualized VList / scroll container, stick-to-bottom, Jump-to-latest pill, prepend stability
│   ├── user_bubble.blood   # Rendered Markdown in 10pt layer2/layer1 bubble, attachments row, hover footer (Copy/Undo/time)
│   ├── markdown.blood      # Headings with inline styles, italics, neutral quotes/bullets, scrollable code cards & tables
│   ├── activity.blood      # Semantic Lucide icons per Act, quiet verb+target, green+/red-, collapsible tool groups, thinking
│   └── questions.blood     # OpenCode-style dock question/permission card
├── composer/
│   ├── composer.blood      # Constant 720pt raised 10pt card, multiline editor with full mouse/selection/scroll, optimistic send
│   ├── pills.blood         # Mode/Model/Effort/Location pills + anchored popovers (Side::Top, 6pt gap)
│   └── autocomplete.blood  # Inline @-mention & /-command popovers above composer
├── inspector/
│   ├── session.blood       # Clean sectioned Session pane (Status/Harness, Context/Cost, Active Work, Actions, path)
│   └── git.blood           # Borderless sliding source switcher, file tree + full-bleed diff split, 1 primary CTA + menu
├── overlays/
│   ├── palette.blood       # Centered Ctrl+K Command Palette & searchable pickers (outside-click dismiss, real scroll)
│   ├── bot_dialog.blood    # Create / Edit Bot modal (name, harness, instructions, schedules, Discord config)
│   └── lightbox.blood      # Image zoom lightbox with animated fade/scale
└── scenes.blood            # Shows scenes for preview / capture / headless audits
```

### Wave 3 — Desktop Core Architecture, Zero-Jank Runtime & Reusable Components
- **Instant Wakeup (`open.blood`):** wire an `eventfd`/pipe into `ui.app.Shell.fd` and signal after every `inbox.send`; stop idle 500ms full-window rebuilds (only tick while a visible elapsed timer, countdown, or active toast needs updating).
- **Design Tokens (`tokens.blood`):** rebuild `Theme` from Base16 with distinct `bg_deep`, `bg_base`, `layer1`, `layer2`, `layer3`, translucent `hover`/`pressed`/`row_active`, `border`/`border_muted`, `diff_ink` (line + word washes), fixing light-mode contrast completely; adopt `ui.Font` (`line_height`, `tabular_digits: true`, tracking).
- **Reusable Component Kit (`components/`):** build clean `button`, `surface`, `feedback` (with `ui.kit.ToastQueue` 4–5s expiry, `ui.kit.TooltipState`, 0.15s→2s copy check tick, 16pt context ring), `popover`, `list_row`, and `diff_view`.
- **Cursors & Interactions:** call `Window.set_cursor` per interactive region (pointer, I-beam, col-resize); dismiss pickers/popovers on outside click; focus daemon-opened menus; reserve image dimensions before load.
- **Composer Overhaul (`composer/`):**
  - Constant `720pt` dock width across new and active threads (zero jump on first send).
  - Evaluate `v.editor` (`ui.SharedDocument`) vs enhanced `TextField`-style hit-testing for full mouse click-to-place, drag selection, double/triple click, shift-click, visible selection fill, `Ctrl+X`, vertical Up/Down line navigation (history only at top/bottom edge), caret blink, and internal vertical scroll past 9 lines.
  - Optimistic clear on send (restore draft on daemon error).
  - Anchor Effort, Mode, Worktree, Machine, Repo pickers as lightweight popovers above their composer pills (`0.12s`, `0.96 → 1.0`).

### Wave 4 — Desktop Views Overhaul (OpenCode Craft Parity)
- **Left Sidebar (`shell/sidebar.blood`):**
  - Cute cat mark + `viz` + `+ New thread` header.
  - Quiet `28pt` single-line rows (edge truncation, zero idle dots, dots/spinner only for active/waiting/failed/unread, subtle harness mark, quiet tabular timestamps).
  - **Bots section:** list state-backed bots with online/Discord indicator + `+ New bot` button opening `bot_dialog.blood`.
  - **Pretty Limits footer:** sentence-case `"Limits"` header, brand mark + real subscription name (**Claude**, **Codex**, **OpenCode Go**, **Antigravity · Gemini**, **Antigravity · Claude/GPT**), crisp capsule progress bars, right-aligned tabular `%` and quiet reset countdowns.
- **Header (`shell/header.blood`):**
  - Trim to sidebar toggle, back arrow (subagents), repo `/` title, `…` overflow menu, `16pt` Context Ring (click/hover shows token/cost/cache breakdown), Git toggle (with change indicator), Session toggle. Remove Linux `⌘` glyph; tooltips everywhere.
- **Conversation & Activity (`timeline/`):**
  - Unified `696pt` column alignment + `L=32 / M=20 / S=16 / NOTICE=12` vertical rhythm with top-room ownership.
  - User Markdown bubble (`layer2`/`layer1`, `10pt` radius, joined-run `4pt` corners, hover Copy/Undo/timestamp footer).
  - Full Markdown polish: italics, styled headings, neutral quotes/bullets, blue strictly for links, horizontal scroll on wide code blocks & tables, hover Copy/Wrap buttons on code blocks.
  - Quiet Activity/Tool rows: semantic Lucide icon per `viz.tool.Act`, clean verb+target, red deletions / green additions, collapsible tool groups with `View.spring_size` fold, Working indicator.
  - Stick-to-bottom conversation scrolling + "Jump to latest" pill + `ui.VList` virtualization.
- **Right Sidebar (`inspector/session.blood` & `inspector/git.blood`):**
  - Redesigned **Session** inspector with clean grouped cards, no duplicate Plan clutter, live Subagents/Background/Scheduled rows, and accessible thread actions.
  - Redesigned **Git Review** inspector with sliding `View.shared` source switcher, wide split file tree + full-bleed memoized diff (`diff_ink` line+word washes, collapsed context, gutter quote button), and **one** primary smart CTA + secondary menu.
- **Motion & Polish:**
  - Wire `pkg/ui` springs (`View.spring` on sidebar/inspector toggle, `View.spring_size` on disclosures, `View.shared` on tabs/segments, `fade_enter`/`fade_exit`/`scale` on popovers/modals/toasts/lightbox, `ui.kit.rolling_number` for live counters/costs), zero bounce, instant hover (`HOVER_FADE = INSTANT`), reduced-motion aware.

### Wave 5 — Upstream `pkg/ui` Toolkit Requests (Tracked Cleanly Outside Gitignored `pkg/ui/`)
If any capability isn't already exposed by the staged Blood release, implement the cleanest native Blood fallback in `src/desktop/` first and track the exact upstream `pkg/ui` additions:
1. Multi-shadow 4-slot elevation stack (`raised`/`floating`/`overlay` far+near+ring+top-lit) in `ui.Style`.
2. Cross-node static-text `selection_group` + native multi-style Unicode paragraph hit-testing (for drag-selecting across user prompt + prose + code + diffs).
3. Programmatic `scroll_to` / `stick_bottom` / scroll-anchor preservation and smooth mouse-wheel physics on `v.scroll`.
4. Text shimmer shader/effect for "Working" state and paced frame-by-frame streaming reveal.

---

## 5. Ground-Up TUI Rewrite (`src/screen/`) (Wave 6)

Apply every visual, architectural, and interaction learning from Desktop directly to `src/screen/`—making the TUI genuinely cohesive, calm, reusable, and feature-complete on top of `pkg/tui` and `pkg/tui/kit`.

### Target Module Structure (`src/screen/`)

```text
src/screen/
├── theme.blood             # Unified Base16 semantic palette matching Desktop surface hierarchy (base/raised/selected/border/diff tints)
├── components/
│   ├── logo.blood          # 18×10 half-block ('▀▄█') themed pixel-art cat face with closed happy eyes
│   ├── sidebar.blood       # Clean Agents + Bots + pretty Limits footer (actual subscription names, crisp bars, reset times)
│   ├── header.blood        # Clean top bar / tab strip with context % + status counts + key hints
│   ├── timeline.blood      # tui.VList-backed virtualized timeline with follow_tail, Jump-to-latest pill, rhythm spacing
│   ├── activity.blood      # Semantic tool glyphs, clean verb+target, green+/red- counts, collapsible tool groups, diffs
│   ├── composer.blood      # tui.TextInputState / editor integration, attachments, inline @ and / menus, status/pill bar
│   ├── inspector.blood     # Redesigned right Session pane (structured sections, context bar, cost, subagents, bg, timers, actions)
│   ├── git_panel.blood     # Redesigned Git review pane (sources, tree/file list, syntax+diff washes, quoting, 1 smart CTA + quick keys)
│   └── overlays.blood      # Command palette, grouped pickers, Bot create/edit modal, confirmation dialogs, auto-expiring toasts
├── scenes.blood            # Shows scenes for preview / capture / tui.TestApp audits
└── ...                     # Runtime/input/host/mouse/clipboard plumbing
```

### TUI Feature & Polish Checklist
- **Shared truth with Desktop:** reads `viz.session.client` for sidebar groups, tool verbs/targets/diff counts, usage rows, session facts, bots, and review next-step.
- **Left Rail:** clean quiet rows (no idle dot clutter), Bots section (`+` to create/edit a bot without config!), and redesigned **Limits** section showing **Claude**, **Codex**, **OpenCode Go**, **Antigravity · Gemini**, **Antigravity · Claude/GPT** with crisp progress bars, tabular `%`, and compact reset times.
- **Empty State:** cute `18×10` pixel-art cat face with closed happy eyes + workspace folder + quick hints.
- **Conversation & Activity:** `tui.VList` with reliable `follow_tail`, visible `↓ Latest` jump pill when scrolled up, semantic tool glyphs, colored `+N` green / `-M` red counts, clean Markdown & syntax-highlighted code blocks, rendered user prompt blocks.
- **Right Panes (Session & Git):** exact same cleaned-up information architecture as Desktop, keyboard & mouse operable, responsive auto-hide on narrow terminals (`< 96` / `< 64` cols).
- **Bot Management in TUI:** `/bot` / command palette / sidebar action to create, edit (harness, instructions, schedules, Discord), and delete bots interactively.
- **Verification:** `tui.TestApp` + `tui.audit_frame` + `tui.audit_focus` across all scenes + ANSI frame captures via `viz tui capture <scene>`.

---

## 6. Execution Waves & Verification Discipline

| Wave | Focus | Owner / Delegation | Verification Gate |
|---|---|---|---|
| **Wave 0** | Test loop speedup (`130s → ~20s`), flaky wait fix, fast `structure`, `AGENTS.md` | Immediate | `just gate` timed before & after |
| **Wave 1** | Usage subscription names + Bots-as-State (SQLite v20, dynamic supervisor, protocol, CLI) + shared `src/session/client/` view-models | Architectural lead (Codex Astra 6.3 once reset + Gemini Neon) | Unit + daemon story tests (`bots`, `usage`, `providers`) + `just gate` |
| **Wave 2** | Full-fledged Mock ACP server + Built-in Blood `preview` / `capture` + layout audit tests | Parallelizable | Render all 9 desktop scenes (dark+light) & TUI captures cleanly |
| **Wave 3** | Desktop core rewrite: `tokens.blood`, `components/`, `Shell.fd` wakeup, cursors, toasts, tooltips, composer + anchored popovers | Codex Astra 6.3 + Gemini Neon | Headless `ui.audit_frame_panes` + `ui.lint_layout` + desktop story tests |
| **Wave 4** | Desktop views rewrite: Sidebar (with Bots & pretty Limits), Header (Context Ring), Timeline/Markdown/Activity, Session & Git Review inspectors, Motion | Codex Astra 6.3 + Gemini Neon | Visual screenshot audit across all 9 dark+light scenes in `~/Projects/viz-screenshots/` |
| **Wave 5** | Brand finish (cat mark embedded in Desktop + pixel cat in TUI + Nix `.desktop` verification) | Fast pass | `nix build` / `just desktop` / `just tui` visual check |
| **Wave 6** | TUI ground-up rewrite (`src/screen/`): reusable components, `tui.VList`, Bots UI, pretty Limits, Session & Git cleanup, pixel cat | Codex Astra 6.3 + Gemini Neon | `tui.TestApp` + `tui.audit_frame` + `just test-tui` + ANSI captures |
| **Final** | Full cleanup, `just gate` + `just gate-deep` | Lead | Every line of `just gate` and `just gate-deep` says `ok` |
