# viz

Persistent terminal workspace for coding agents, written in Blood. Open a directory, run several agent conversations across machines, leave, come back, step in, continue.

## Architecture & invariants

- **Strict client–server boundary:** The daemon owns SQLite, Git, worktrees, blobs, live ACP harness sessions, timers, and connectors. Clients (`viz.screen`, `viz.session`, `viz.command`, `viz.client`) hold zero repo/Fs/Git/SQL capabilities — enforced by Blood's effect checker.
- **Plain ACP for execution:** viz speaks ACP v2, and v1 to harnesses that have nothing newer. All share one lifecycle with live warm sessions (`initialize` → `session/new|resume` → idle pool, evicted on idle TTL/LRU/undo/shutdown; no cached `usual` settings table). Only the bridge (`src/bridge`) may know harnesses apart.
- **HTTP + SSE transport:** Clients use the Unix socket of the viz next door. Only daemons talk to other machines, over the same socket forwarded by the owner's `ssh`. A fingerprint of every message type, derived while compiling, keeps two different builds from misunderstanding each other.
- **One test world:** `Daemon`, `Git`, `Clock`, `Fs`, `Tty`, `sql.Db`, and `discord.Town` are Blood effects, so full multi-agent and TUI scenarios replay deterministically from a seed in memory.

## Built so far (brief)

- **Core engine & CLI:** SQLite store, FTS5 search, live warm ACP sessions (no `usual` cache), harness switching with conversation handoff, steering with 400ms tool-batch settle window (`Enter` waits, `Enter` again cuts now, `↑` brings back), automatic permission grants, question forms, timers/cron, Discord bot connector.
- **Checkpoints & diffs:** Hidden Git snapshots around turns and mutating tool calls, inline tool diffs, whole-turn & whole-thread diff review (`Ctrl+X G`, `viz diff`) with `Tab` line-quoting, selective `undo` / `redo`.
- **Threads on other machines:** every thread of every linked machine is in one list, the latest used first. The other machine runs the agent and has the conversation; here is a reference, relayed live. Starts happen once and stops are never forgotten, proven over every order of drops and crashes (`src/away`).
- **TUI:** Tabbed workspace, Base16/Stylix theme, custom `terminal.Host` loop, parsed Markdown with wrapping tables, OSC 8 hyperlinks (web + `file://` + Discord), mouse selection/copy/paste/cut, `$EDITOR` handoff, unified one-row tool calls (`Ctrl+T` details, `Shift+Tab` effort), Herdr status reporting.

## Now

What is being worked on, in order. Tick an item when its checks pass. A new idea goes in the roadmap below, not in here.

**The reduction, the bridge and what followed**
- [x] The reduction pass: Blood 0.0.22 from `grisetio/blood-nix`, the standard library instead of our own helpers, fewer flags and
  caches, `blood test` in half the time, and Blood tests instead of scripts.
- [x] Design faults it left: `Request.To { thread, ask }` and `Update.In { thread, event }`, no `…On` twins, one `Popup`, one derive for
  the words of ACP, and no flags that other fields already tell.
- [x] The bridge (`src/bridge`): one wrapper around ACP that makes every harness look the same.
- [x] Compaction and cached tokens, as its first new gap.
- [x] Harnesses have names for people, and the line under the prompt says how the agent is doing, what it runs on and how full its context is.
- [x] A real compaction in Claude (`23k → 7.7k`), and a real refused one in Codex.
- [ ] Watch one succeed in Codex, once its quota is back, and one that dsh and agy do by themselves. To them `/compact` is only text.
- [x] How long an idle session stays open is a setting, for all harnesses and for each.
- [x] `vidhanix` sets `name` and `idle_timeout`, with the viz that knows them.

**Then:** every request typed (roadmap 6).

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

### 5. Usage limits
Context, cost, cached tokens and compactions are shown, from what ACP says. What each harness says was checked on 2026-12-24 against
`claude-agent-acp` 0.119.2, `codex-acp` 2.17.0, dsh 0.3.0-rc.4 and agy 1.6.2:

| | Context used, size | Cost | Cached tokens | Compaction |
|---|---|---|---|---|
| Claude | yes | yes | per turn | yes |
| Codex | yes | no | per turn | yes |
| dsh | yes | no | no | a smaller context afterwards |
| agy | yes | no | per turn | a smaller context afterwards |

- **Never add up usage or guess at a missing number.** Most of T3 Code's fixes here were for counting twice. In ACP v1, cached tokens
  come from a `usage` that the schema has dropped. v2 only has a draft called `token_usage`: it tells of each call of a model once, so
  a turn's are added up, and nothing else is. Look at it again once it is stable.
- **Not worth taking from T3 Code:** compacting idle threads by itself, countdowns to when a cache expires, and reading harnesses' own
  history files.
- **Subscription usage limits:** 5-hour and weekly limits in the bottom-left, behind one Blood service (one layer per provider, fake for tests).

### 6. One list of what can be asked
The command line stays written by hand: `new` joins paths, knows its thread and turns three options into settings, and a derive that is told
all that is longer than what it replaces. What did go wrong is requests that no command sends. So a test has one exhaustive `match` from a request to
the line that asks it, or to why there is none, and checks that typing the line gives the request back. A new request then doesn't compile
until someone decides, and a field that gets lost on the way fails.
- **To decide:** the shell can't rename, archive or delete a thread, or list the harnesses. The screen can't archive or delete either.

### 7. Polish
- **Screen cleanup & comfort:** Expandable tool output; harness slash commands; elapsed time; recent models; paginate past the latest 50 turns; fork a thread; live test against Claude, Codex, and real Discord bots.
- **Start migrations afresh:** once every machine's database is at version 9, the schema can be one text again. Replaying nine steps is
  about half of what `blood test` does.

## Owner decisions

- **All Blood.** Strict client–server boundaries (server owns files/repos/blobs/sessions; clients stay thin).
- **Live warm ACP sessions, no `usual` cache.** Delete stale caches instead of papering over cold starts.
- **Generic ACP execution**; only the bridge (`src/bridge`) may know harnesses apart.
- **Steering:** Soft `Enter` waits for tools + 400ms settle window (or cancels on first post-tool speech; a tool that starts within the window passes it over only once); `Enter` again on an empty prompt / `--now` cuts immediately; `↑` recalls to composer.
- **Several machines:** a way to run threads elsewhere and split work. Only daemons talk to each other, directly over the owner's `ssh`; no central hub.
- **UI:** Threads by last use, two rows each, never grouped by project. No key reminders on screen: `Ctrl+X` lists every key. Below 64 columns no margins. One row per finished tool call + inline diff; `Ctrl+T` details, `Shift+Tab` effort; Base16/Stylix colours only; Herdr driven by TUI; no desktop notifications.
