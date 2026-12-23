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
| Send while busy steers | Keep in the TUI; `viz send` still needs `--interrupt` | Owner, 2026-12-23. Waiting takes too long. ACP can't add to a running turn, so viz stops it and resumes the session. |
| Forced full access | viz grants every permission request | Owner, 2026-12-23. Questions with several ways to say yes, and forms, still reach a person. |
| Worktrees | Keep, creation only | Git owns them. |
| Subagents | Keep, local only | A thread with a parent. No separate table until spawn retries need one. |
| Search | Keep, newest first | Finding old work matters; ranking barely does. |
| Federation | **Deleted** (owner, 2026-12-22) | `ssh host viz` covers it. No peers, tailnet admission or remote subagents. |
| Discord inside the server | A **connector** in its own namespace, configured per bot | Other services can be added without touching the engine. See [Connectors](#connectors). |
| Bots | A named thread with a home directory | No second execution model. |
| Timers | Keep in viz, rebuilt on a `Clock` service | Portable without systemd, and testable on a fake clock. See [Timers](#timers). |
| Client | One TUI now | Share the session model, agent tree, tabs, drafts and live updates with any future desktop view. |

## Shape

```text
viz tui ──┐
viz CLI ──┴─ Unix socket ─ Workspace ─┬─ Store       (threads, turns, entries, timers, search)
                                      ├─ Git         (worktrees)
                                      ├─ Timers      (one loop, next due time)
                                      ├─ Run*        (a conversation with an `Agent`: a harness process, or a script in tests)
                                      └─ Connector*  (one task per bot and service, e.g. Discord)
```

- `sql.Db`, `Process`, `Fs` and `Clock` are Blood services. Live layers are wired in `main`; tests provide scripted ones
  under `Tasks.Deterministic`, so cancel-versus-finish races replay from a seed. This is Blood's best argument.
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

**Where it is (2026-12-22):** 1 and 2 are done. 3 works with DeepSeek; Claude and Codex are untried. 4 runs
end to end against a fake Discord, not yet the real one. 5 has an interactive TUI and CLI. Long transcript testing continues.

Rust viz stays the daily driver until step 6, and the port uses its own state directory. A *stop* means pausing to ask the owner.

1. **Run loop.** One scope owning a child, a command channel and a cancel, eight at once, with noisy stderr, partial
   lines and stalls. *Stop if* it needs busy polling, `std.Unsafe` across the code, or leaks anything over 1,000 cancels.
2. **Store under fire.** The real schema behind a `Store` service; `kill -9` during writes, checked by stock SQLite.
   *If bsqlite loses an acknowledged turn*, bind stock SQLite over FFI and rerun. *Stop if* that fails too.
3. **Real harnesses.** Claude and Codex: prompt, tool calls, a question, cancel, resume. *Stop if* it needs a Rust proxy.
4. **Connectors and timers.** A scripted connector first, then Discord in a real DM. Timer races replayed from seeds on
   `SimClock`. *Stop if* fake and real clocks disagree in ways tests cannot catch.
5. **Socket and TUI.** Attach, stream a long transcript with tables, code, emoji and CJK, resize, detach, reattach.
   *Stop if* `pkg/tui` has to be replaced.
6. **Live in it.** Real daily work, including one Blood upgrade. *Stop on* any memory corruption or miscompile in safe
   code, or if the upgrade costs more than the feature work around it.


## Owner decisions

2026-12-22: port to Blood, all of it. No federation. viz runs its own timers, without systemd. Connectors stay inside viz,
one namespace per service, configured per bot; Discord is required.

## Toolchain

[blood-nix](https://github.com/polyvariant/blood-nix) supplies the compiler, dev shell toolchain and
`buildBloodApplication`. The flake follows its nixpkgs pin to use the cached compiler. The existing
`nix run .#blood-bin -- new app` command still works.

Blood fetches dependencies from `package.lock` in a fixed-output derivation. The sandbox builds the release
offline and checks that the installed daemon can create and list a thread. Home Manager uses a separate
`viz/workspace` directory under XDG state.
