# viz from zero, in Blood

Status: porting, started 2026-12-22. Scope: server and TUI. The Rust version is on `tui-redesign`.
Evidence is marked **ran** (executed with blood 0.0.19), **read** (found in its source) or **unknown**.

The main risk is the language: Blood is pre-alpha, its ownership checker
[admits known gaps](https://github.com/anomalyco/blood/blob/v0.0.19/.github/SECURITY.md), and nobody has run a daemon on it
for weeks yet.

## The product

Open a directory, start several agent conversations, leave, come back, see what happened, step in, continue.
Conversations outlive processes and stay readable when execution fails. Everything else has to earn its place.

## Every decision, questioned

| Today | From zero | Why |
|---|---|---|
| Daemon | Keep | Work must survive closing the terminal. |
| ACP | Keep, as one adapter | It buys every harness for one integration. |
| SQLite, one running turn per thread | Keep | The best decision in the current design. |
| Custom framed RPC | HTTP over a Unix socket, updates as server-sent events | Blood's `http` already does it, and `curl` can drive it. |
| Actor per thread | A **run** per active turn | A thread is data. Only a run needs a process, a scope and memory. |
| Harness catalog, startup probes | Delete | Ask the harness when it is selected; validate against the live session. |
| Tool calls | One `Act` per call: run, read, write, edit, search, find, list, fetch, look up | Owner, 2026-12-23. Harnesses name the same few tools differently. `src/tool` is the only place that may know which harness does what; running them stays plain ACP. |
| Send while busy | It waits for the running tool, then steers; `--now` and Ctrl+Enter don't wait | Owner, 2026-12-23, after T3 Code. ACP can't add to a running turn, so viz stops it between tools and resumes the session, the same for every harness. |
| Forced full access | viz grants every permission request | Owner, 2026-12-23. Questions with several ways to say yes, and forms, still reach a person. |
| Worktrees | Keep, creation only | Git owns them. |
| Subagents | Keep, local only | A thread with a parent. No separate table until spawn retries need one. |
| Search | Keep, newest first | Finding old work matters; ranking barely does. |
| Federation | **Deleted** (owner, 2026-12-22) | `ssh host viz` covers it. No peers, tailnet admission or remote subagents. |
| Discord inside the server | A **connector** in its own namespace, configured per bot | Other services can be added without touching the engine. See [Connectors](#connectors). |
| Bots | A named thread with a home directory | No second execution model. The config's harness is only where it starts. |
| Timers | Keep in viz, rebuilt on a `Clock` service | Portable without systemd, and testable on a fake clock. See [Timers](#timers). |
| Client | One TUI now | Share the session model, agent tree, tabs, drafts and live updates with any future desktop view. |

## Shape

```text
viz tui ──┐
viz CLI ──┴─ `Daemon` ─── Workspace ─┬─ Store       (threads, turns, entries, timers, search)
                                      ├─ Git         (worktrees, snapshots)
                                      ├─ Timers      (one loop, next due time)
                                      ├─ Turn*       (a conversation as a value; a harness process or a script moves its bytes)
                                      └─ Connector*  (one task per bot and service, e.g. Discord)
```

- `sql.Db`, `Process`, `Fs` and `Clock` are Blood services. So are `Git` and `Daemon`, the socket clients talk to.
  Tests provide all of them in memory, so a whole viz with many agents replays from a seed. This is Blood's best argument.
- Leaving a run's scope kills its process group. `IoChild` is linear, so forgetting to is a compile error (**ran**: the
  checker rejected exactly that bug in the first spike).
- Subscribers get a snapshot, then deltas. A slow one is dropped and takes a new snapshot; a run never waits on a screen.
- Prompts commit before dispatch. A restart marks unfinished turns interrupted. Nothing is replayed.
- An entry is one piece of a turn (text, thought, tool, plan), keyed by turn and place. Changing it replaces it, so the
  store and every screen apply the same update.
- The workspace includes viz, standalone `acp` and `discord` packages, and test programs under `tools/`.

## Connectors

A connector carries one bot's conversations to and from an outside service. Connectors live inside viz, one namespace each.

```toml
[bots.keeper.discord]
token = { file = "/run/secrets/discord-bot" }
users = ["198273645091827364"]       # who the bot listens to
channels = ["1319482207996870718"]   # and where; both must match. Direct messages need only an allowed user
```

- `viz.connector.Config` is an enum with a variant per service, so a new service is a new variant and the compiler lists
  every place that must handle it.
- A connector knows two things: hand viz an incoming message, and deliver a reply or a typing state. Login, formatting,
  message splitting and who may write to the bot stay in its own namespace.
- Each one runs in its own task. A failure shows on its bot and is retried; threads and other connectors carry on.
- A bot is one lasting chat with one memory. A message from Discord, another bot or a timer arrives as a prompt that says
  where it is from. What the bot writes is seen in viz only; it reaches anyone else with a command (`viz discord reply`,
  `send`, `react`, `read`, `viz message BOT`), and doing nothing ends the exchange.
- On Discord a bot wakes for a direct message, a tag or a reply. An untagged message wakes it only if it spoke in the channel's
  last 5, and it judges whether that was meant for it. Bots hear each other only when tagged, and stop after 20 messages
  without a person.
- A stranger's words reach a bot only as a quote in an allowed person's reply, or when it reads a channel, marked as untrusted.
- SQLite holds prompts, source IDs, links and the inbox for each busy bot. Starting a turn consumes its queued message
  in the same transaction. After a restart unfinished messages appear as interrupted turns for the owner to retry. Screens show the bot's chat, never a copy of Discord.
- Discord uses Blood's own TLS, which its authors call unaudited. The bot token passes through it.

## Timers

One loop in the daemon: find the next due time, wait for it or for a change, fire, repeat. Reminders and cron schedules
share it.

- Fake time in tests. **ran**: a wait eight hours out ends exactly on time under `SimClock`, with no real waiting.
- Waits are capped at a minute and checked against wall time, so sleep and clock changes cannot strand a timer.
- Missed one-shot reminders fire once on wake; missed recurring ones are skipped, as today.
- The daemon must be running. Run `viz serve` or enable the optional Home Manager user service.
- Cron parsing comes from `pkg/schedule` and time zones from `pkg/time` (**read**).

## Can Blood do it?

| Need | State | Evidence |
|---|---|---|
| ACP over a piped child | Good | **ran**: DeepSeek, and thousands of scripted turns |
| Killing process groups | Good | **ran**: 200 spawn/kill rounds on 8 workers, 0 surviving grandchildren, descriptors 4 → 4 |
| SQLite schema | Good | **ran**: `0001_schema.sql` unchanged on `bsqlite`; partial unique index, upsert, `RETURNING`, cascades; stock SQLite reports `integrity_check` ok |
| Full-text search | Usable | **ran**: contentless-delete FTS5 inserts, `MATCH`, trigger deletes. `bm25()` and `rank` fail |
| Correlated subqueries | Quirk | **ran**: refused with `Error.Usage` unless the inner table has an alias |
| Unix socket, signals | Good | **ran** with the HTTP daemon, CLI and signal shutdown |
| JSON, JSON-RPC | Good | **ran** with `pkg/acp` against DeepSeek and a scripted agent |
| TUI | Working | **ran** `tools/tui --check` with the real terminal loop, workspace updates, tabs and resizing |
| Waiting on a child *and* commands | Good enough | **ran**: `IoChild` lends no descriptor, so a run reads in 20 ms slices; twelve cost 1% of a core |
| Crash durability | Good | **ran**: 60 `kill -9`s across 4 writers, 150,166 acknowledged turns, none lost, stock `integrity_check` ok. Power loss untested |
| Weeks of uptime | **Unknown** | No evidence exists for anyone yet |
| Inline images in the TUI | Missing | **read**: no outgoing image renderer in `pkg/tui` |
| TLS (Discord) | **Risky** | Unaudited by its own warning. Accepted by the owner's choice of all Blood |

Two costs outside the table: there is no compatibility before 1.0, and the project takes no outside pull requests, so
a blocking compiler bug waits on upstream.

## Plan

**Where it is (2026-12-23):** the engine, store, socket, connectors and CLI work. The TUI is close to daily use. Claude and
Codex, a real Discord and a week of real work are untried. Rust viz stays the daily driver until then, and the port uses its
own state directory.

Done: wrapped prompt, steering, automatic permissions, question forms, a row for each tool call, Markdown, selecting and copying with the mouse, Herdr, Base16 and Stylix,
threads by repository, model, effort, mode and harness switching with a handoff.

1. **Keys and editor.** Done. Recent models moved to step 6.
2. **Checkpoints and Git.** A hidden checkpoint around every turn and tool call, so any tool's edits show as an inline diff.
   *Done*, and so are diffs by turn and thread, whose lines can be quoted into the prompt. Next: commit, merge, clean up. No GitHub yet. The
   handoff then lists commands and changed files.
   Undo and redo are *done*: only files the undone turns touched go back, after a snapshot to redo from.
3. **Orchestration in the CLI.** Presets (`viz new --as flash`), a setup command for new worktrees, several children at once,
   `viz wait` for any or all, only the final answer, stopping a whole tree, limits on depth and number. Starting children
   from the TUI, moving between parent and child, what needs you, cost per tree. Parents wait; nothing notifies them.
4. **Usage.** 5-hour and weekly limits of each subscription, bottom left. One service, a layer per provider, a fake for tests.
5. **One test world.** *Done.* The connection, a turn and Git are effects, so the real screen, commands and workspace run with
   scripted agents in memory. `tools/e2e` keeps the socket, signals and `kill -9`. Discord's run in memory too, on `discord.Town`.
6. **Comfort.** Expandable tool output, `@` files, the harness's own slash commands, image paste, centred pickers, elapsed time, recent models.
7. **Live in it.** Claude and Codex, a bot on the real Discord with stricter permissions per bot, one Blood upgrade.
   *Stop on* any memory corruption or miscompile in safe code.

### From the review of 2026-12-23

Neon read the code with fresh eyes, as a viz thread. Its bugs that held up are fixed: redo after a branch was given up, a
harness that lost its session, words lost when viz closes, endless Discord retries. Still to do, in this order:

1. **Commit and clean up** a thread's worktree (step 2 above). Diffs by turn and thread are *done*, with line comments: quoted
   lines go into the prompt and are sent as an ordinary message, so there is no second kind of comment to keep.
2. **`viz wait ID... --any`**, a mark in the agent tree for threads that need you, and a key that goes to the next one.
3. **What a harness printed to stderr** goes with its failure. Now it says only "exited before finishing".
4. **`Screen`'s popups as one value** instead of a mode, a saved draft and a cursor that must agree.
5. Later: more than the latest 50 turns, forking a thread, derived ACP codecs, one decode for the config.

Not now: Git's work under the desk's lock. Neon put it first, but adding a worktree took 8 ms on viz, 18 ms on vidhanix and 256 ms
on 30,000 files (measured 2026-12-23), and Blood's server runs one handler at a time anyway.

## Owner decisions

2026-12-22: port to Blood, all of it. No federation. viz runs its own timers, without systemd. Connectors stay inside viz,
one namespace per service, configured per bot; Discord is required.

2026-12-23: permissions are always granted. What is said to a busy thread waits for the running tool as one message, which can be edited, hurried or taken back. Harnesses run on plain ACP, without special cases; only recognising tool calls may know them apart. The CLI does everything, without MCP. Parents
run `viz wait`; children never notify them. A finished tool call is one row, with its diff under it; they are never counted together. Herdr is told by the TUI, not the daemon. No
desktop notifications. Snapshots learn from T3 Code, opencode, Cline and Zed. Threads and bots move between harnesses. Colours are Base16 throughout. GitHub waits; Git doesn't.

## Toolchain

[blood-nix](https://github.com/polyvariant/blood-nix) supplies the compiler, dev shell toolchain and
`buildBloodApplication`. The flake follows its nixpkgs pin to use the cached compiler. The existing
`nix run .#blood-bin -- new app` command still works.

Blood fetches dependencies from `package.lock` in a fixed-output derivation. The sandbox builds the release
offline and checks that the installed daemon can create and list a thread. Home Manager uses a separate
`viz/workspace` directory under XDG state.
