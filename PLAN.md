# viz

Persistent terminal workspace for coding agents, written in Blood. Open a directory, run several agent conversations across machines, leave, come back, step in, continue.

## Architecture & invariants

- **Strict client–server boundary:** The daemon owns SQLite, Git, worktrees, blobs, live ACP harness sessions, timers, and connectors. Clients (`viz.screen`, `viz.session`, `viz.command`, `viz.client`) hold zero repo/Fs/Git/SQL capabilities — enforced by Blood's effect checker.
- **Plain ACP for execution:** All harnesses share one ACP lifecycle with live warm sessions (`initialize` → `session/new|load` → idle pool, evicted on idle TTL/LRU/undo/shutdown; no cached `usual` settings table). Only tool-call classification (`src/tool`) may know harness names apart.
- **HTTP + SSE transport:** Clients use the Unix socket of the viz next door. Only daemons talk to other machines, over the same socket forwarded by the owner's `ssh`. A fingerprint of every message type, derived while compiling, keeps two different builds from misunderstanding each other.
- **One test world:** `Daemon`, `Git`, `Clock`, `Fs`, `Tty`, `sql.Db`, and `discord.Town` are Blood effects, so full multi-agent and TUI scenarios replay deterministically from a seed in memory.

## Built so far (brief)

- **Core engine & CLI:** SQLite store, FTS5 search, live warm ACP sessions (no `usual` cache), harness switching with conversation handoff, steering with 400ms tool-batch settle window (`Enter` waits, `Ctrl+Enter` cuts now, `↑` brings back), automatic permission grants, question forms, timers/cron, Discord bot connector.
- **Checkpoints & diffs:** Hidden Git snapshots around turns and mutating tool calls, inline tool diffs, whole-turn & whole-thread diff review (`Ctrl+X G`, `viz diff`) with `Tab` line-quoting, selective `undo` / `redo`.
- **Threads on other machines:** every thread of every linked machine is in one list, the latest used first. The other machine runs the agent and has the conversation; here is a reference, relayed live. Starts happen once and stops are never forgotten, proven over every order of drops and crashes (`src/away`).
- **TUI:** Tabbed workspace, Base16/Stylix theme, custom `terminal.Host` loop, parsed Markdown with wrapping tables, OSC 8 hyperlinks (web + `file://` + Discord), mouse selection/copy/paste/cut, `$EDITOR` handoff, unified one-row tool calls (`Ctrl+T` details, `Shift+Tab` effort), Herdr status reporting.

## Roadmap (what's next)

### 0. Git panel
Review, commit, merge and clean up worktrees in a pane beside the conversation: [PLAN-GIT.md](PLAN-GIT.md). It takes over `/diff`.

### 1. Several machines, continued
Threads run on other machines with `viz new --on NAME` or Ctrl+X O. Next, as use shows the need:
- **What a machine offers:** its own repositories to choose from. It offers its harnesses and models already.
- **Moving a thread to another machine:** with its conversation, commits nobody pushed and uncommitted work. Builds on the Git panel.
- **Reminders:** `viz timers` over every machine. It only knows this one's now.
- **Avoid:** a hub, a relay, accounts, pairing codes, capability flags, and clients that talk to any viz but the one next door.

### 2. Attachments, `@file`, Kitty Paste & Inline Images
- **Server-owned content-addressed blobs:** `viz.blobs.Blobs` (`VIZ_DIR/blobs/sha256/<shard>/<hex>` + SQLite `blobs` table, 20 MiB/blob, 40 MiB/prompt). Out-of-band upload/fetch by SHA-256 digest (ready for cross-environment blob transfer & client caching by digest, never by signed URL).
- **In-message pills & `@file`:** `Anchor { start, end, target }` embedded alongside `prompt: str` for `Blob` and `File` refs; atomic deletion & cursor snapping in `Editor`; server-side `Request.Files` via `viz.git.Git.files` + `fuzzy` ranking (zero client repo access); ordered `acp.ContentBlock` (`Text`, `Image`, `ResourceLink`) + `viz send --attach`.
- **Kitty protocols (on our custom host loop):**
  - **OSC 5522 clipboard paste:** Intercept OSC 5522 replies directly on `Host.read` before `step_host_bytes` (works over SSH), falling back to `wl-paste`/`xclip`/`pbpaste`.
  - **Kitty graphics output:** Decode/size with Blood's `image` package, render via Kitty Unicode placeholders (`U+10EEEE` on `rt.grid` + `terminal.write_passthrough`), with halfblock fallback for non-Kitty terminals.

### 3. Lean Live Markdown Composer
- Pure `src/screen/draft.blood` (~250 LOC over `md.parse_events` + `v.input_span`): dim Markdown delimiters, style headings/bold/italic/code/fences and inline `@file`/attachment pills, and smart list/quote continuation on newline.

### 4. Orchestration
- **Handoffs:** include commands and changed files when a thread changes harness.
- **Multi-thread orchestration:** `viz wait ID... --any`, presets (`viz new --as flash`), stopping a whole tree, a key that jumps to the next thread with a question, cost per tree.
- **Diagnostics:** Capture and attach a harness's stderr when it exits abnormally instead of only `"the harness exited before finishing"`.

### 5. Usage Limits & Polish
- **Subscription usage limits:** 5-hour and weekly limits in the bottom-left, behind one Blood service (one layer per provider, fake for tests).
- **Screen cleanup & comfort:** Unify `Screen`'s popups into one enum instead of separate mode/draft/cursor fields; expandable tool output; harness slash commands; elapsed time; recent models; paginate past the latest 50 turns; fork a thread; live test against Claude, Codex, and real Discord bots.
- **Move remaining shell tests to Blood:** Port `e2e`, `e2e-discord`, `cancels`, and `crash` to Blood tests so protocol changes break compilation instead of text greps.

## Owner decisions

- **All Blood.** Strict client–server boundaries (server owns files/repos/blobs/sessions; clients stay thin).
- **Live warm ACP sessions, no `usual` cache.** Delete stale caches instead of papering over cold starts.
- **Generic ACP execution**; only tool-call recognition (`src/tool`) may know harnesses apart.
- **Steering:** Soft `Enter` waits for tools + 400ms settle window (or cancels on first post-tool speech); `Ctrl+Enter` / `--now` cuts immediately; `↑` recalls to composer.
- **Several machines:** a way to run threads elsewhere and split work. Only daemons talk to each other, directly over the owner's `ssh`; no central hub.
- **UI:** Threads by last use, two rows each, never grouped by project. No key reminders on screen: `Ctrl+X` lists every key. Below 64 columns no margins. One row per finished tool call + inline diff; `Ctrl+T` details, `Shift+Tab` effort; Base16/Stylix colours only; Herdr driven by TUI; no desktop notifications.
