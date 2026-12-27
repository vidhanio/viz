# viz

Persistent terminal workspace for coding agents, written in Blood. Open a directory, run several agent conversations across machines, leave, come back, step in, continue.

## Architecture & invariants

- **Strict client–server boundary:** The daemon owns SQLite, Git, worktrees, blobs, live ACP harness sessions, timers, and connectors. Clients (`viz.screen`, `viz.session`, `viz.command`, `viz.client`) hold zero repo/Fs/Git/SQL capabilities — enforced by Blood's effect checker.
- **Plain ACP for execution:** viz speaks ACP v2, and v1 to harnesses that have nothing newer. All share one lifecycle with live warm sessions (`initialize` → `session/new|resume` → idle pool, evicted on idle TTL/LRU/undo/shutdown; no cached `usual` settings table). Only the bridge (`src/bridge`) may know harnesses apart.
- **HTTP + SSE transport:** Clients use the Unix socket of the viz next door. Only daemons talk to other machines, over the same socket forwarded by the owner's `ssh`. A fingerprint of every message type, derived while compiling, keeps two different builds from misunderstanding each other.
- **One test world:** `Daemon`, `Git`, `Clock`, `Fs`, `Tty`, `sql.Db`, and `discord.Town` are Blood effects, so full multi-agent and TUI scenarios replay deterministically from a seed in memory.

## Built so far (brief)

- **Core engine & CLI:** SQLite store, FTS5 search, live warm ACP sessions (no `usual` cache), harness switching with conversation handoff, steering with 400ms tool-batch settle window (`Enter` waits, `Enter` again cuts now, `↑` brings back), automatic permission grants, question forms, timers/cron, Discord bot connector.
- **Checkpoints & diffs:** Hidden Git snapshots around turns and mutating tool calls, inline tool diffs, a Git panel beside the conversation (`Ctrl+X G`, `viz diff`, `viz checkout`) that shows the branch, uncommitted work, a commit, the thread or its last turn, with `Tab` line-quoting. It commits ticked files, drafts commit messages, pushes, pulls, starts threads in managed worktrees, lands branches (squashing by default or keeping commits after a `git merge-tree` dry-run), cleans up merged worktrees and branches (`viz land`, `viz clear`), and opens/displays GitHub pull requests with status checks (`viz pr`, `viz draft-pr`). And selective `undo` / `redo`.
- **Threads on other machines:** every thread of every linked machine is in one list, the latest used first. The other machine runs the agent and has the conversation; here is a reference, relayed live. Starts happen once and stops are never forgotten, proven over every order of drops and crashes (`src/away`).
- **Attachments:** Files and pictures are blobs the daemon keeps by SHA-256 (`src/blobs`, 20 MiB each, 40 MiB a prompt), uploaded and
  fetched over `/blobs` and never by path. A prompt is text with anchors into it (`viz.protocol.Written`), so an agent gets words,
  images and links in the order they were written, and `@file` and pasted pictures are pills that go as a whole. Clients never read the
  repository: `Files` asks the daemon, here or on the machine where the thread will run. What a prompt or a moving thread attaches goes to
  its machine first, as this machine's store has it and not as a client said. Pictures show in the conversation with Kitty's graphics, or as half blocks.
- **TUI:** Tabbed workspace, Base16/Stylix theme, custom `terminal.Host` loop, parsed Markdown with wrapping tables, OSC 8 hyperlinks (web + `file://` + Discord), mouse selection/copy/paste/cut, `$EDITOR` handoff, unified one-row tool calls (`Ctrl+T` details, `Shift+Tab` effort), Herdr status reporting, and a live Markdown prompt composer with list/quote continuation.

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
- [x] Every request mapped to a CLI command (or explicit internal reason) with compile-time exhaustive check + CLI `rename`/`archive`/`delete`/`harnesses` and TUI `/archive`/`/delete`.
- [x] Git panel complete: diff review, commit/draft/push/pull, managed worktrees, `merge-tree` dry-run merge (`land`), worktree/branch cleanup (`clear`), and GitHub pull requests (`pr` / `draft-pr`).

## Roadmap (what's next)

### 1. Several machines, continued — done
- [x] **What a machine offers:** its own repositories to choose from, with `viz repos --on NAME` and `/repo`.
- [x] **Moving a thread to another machine:** with its conversation, commits nobody pushed, uncommitted work and reminders
  (`viz move`, `/move`). It keeps its number here, and `moves` holds what was sent until the other machine has it.
- [x] **Reminders:** `viz timers` over every machine, and `viz forget --on NAME`.
- **Avoid:** a hub, a relay, accounts, pairing codes, capability flags, and clients that talk to any viz but the one next door.

### 2. Attachments, `@file`, Kitty paste and inline images (done)
What was built is under **Attachments** above. Left, as use shows the need:
- **Pictures of a thread on another machine:** what was attached there shows as words here, since blobs only travel with a prompt or a
  thread to the machine that works on it.
- **Sweeping blobs** that no turn attaches any more. They are kept for good now.

### 4. Orchestration (done)
- [x] **Handoffs:** include commands and changed files when a thread changes harness.
- [x] **Multi-thread orchestration:** `viz wait ID... --any`, presets (`viz new --as flash`), stopping a whole tree, a key that jumps to the next thread with a question, cost per tree.
- [x] **Diagnostics:** Capture and attach a harness's stderr when it exits abnormally instead of only `"the harness exited before finishing"`.

### 5. Usage limits (done)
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
- [x] **Subscription usage limits:** 5-hour and weekly limits at the foot of the agents and in `viz limits`. The daemon asks the providers in a task of
  its own, when it starts and then every five minutes, and tells clients what changed (`Update.Limits`). No request ever waits for a provider.
  Only providers of configured harnesses are asked, with the login their own program keeps, and `usage_limits = false` asks nobody. One that
  doesn't answer keeps its last numbers. `viz.limits.Limits` is the service, and `providers_tests.blood` runs its real layer against a local server.

### 7. Polish
- [x] **Screen cleanup & comfort:** what tools put out and child sessions say (`Ctrl+T`), the seconds a turn runs, recent models first in `/model`,
  and turns past the latest page (`PageUp`, the wheel, `viz show --before TURN`).
- [x] **A thread can always be opened:** a tool's output is stored once, when it is over, and only the last 16 KiB of it. A page of a thread has at most 50
  turns, 2 MiB of outputs and patches with the latest first, and 6 MiB in all. A client takes no more than 8 MiB.
- [x] **Child sessions count as work:** what waits for a turn goes in once they are done, as with tools.
- **Dropped: forking a thread.** The owner has no use for it.
- **Left:** a live test against Claude, Codex and real Discord bots.
- **Start migrations afresh:** once every machine's database is at version 18, the schema can be one text again. Replaying the steps is
  about half of what `blood test` does.

## Owner decisions

- **All Blood.** Strict client–server boundaries (server owns files/repos/blobs/sessions; clients stay thin).
- **Live warm ACP sessions, no `usual` cache.** Delete stale caches instead of papering over cold starts.
- **Generic ACP execution**; only the bridge (`src/bridge`) may know harnesses apart.
- **Steering:** Soft `Enter` waits for tools + 400ms settle window (or cancels on first post-tool speech; a tool that starts within the window passes it over only once); `Enter` again on an empty prompt / `--now` cuts immediately; `↑` recalls to composer.
- **Several machines:** a way to run threads elsewhere and split work. Only daemons talk to each other, directly over the owner's `ssh`; no central hub.
- **UI:** Threads by last use, two rows each, never grouped by project. No key reminders on screen: `Ctrl+X` lists every key. Below 64 columns no margins. One row per finished tool call + inline diff; `Ctrl+T` details, `Shift+Tab` effort; Base16/Stylix colours only; Herdr driven by TUI; no desktop notifications.
