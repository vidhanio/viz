# viz

A persistent workspace for coding agents, written in [Blood](https://github.com/anomalyco/blood).
Use the native desktop GUI (`viz gui`), terminal UI (`viz`), and CLI against the same daemon.

## Try it

On Linux, `nix build` produces `result/bin/viz`, with the compiler from
[blood-nix](https://github.com/grisetio/blood-nix). In the dev shell you can also run
`blood build viz.main -o ./viz`. This example assumes `dsh` is installed and configured for ACP.

```sh
nix build
export PATH="$PWD/result/bin:$PATH"
unset VIZ_CONFIG VIZ_THREAD
export VIZ_DIR="$(mktemp -d "$HOME/viz-try.XXXXXX")"
printf '[harnesses.dsh]\ncommand = ["dsh", "--profile", "acp"]\n' > "$VIZ_DIR/config.toml"
viz serve &
daemon=$!
```

Once the daemon starts, use the same shell to try a thread. Keep the daemon running for reminders and bots.

```sh
viz                               # opens the terminal UI, Ctrl+Q returns to the shell
viz gui                           # opens the native Blood desktop GUI (Ctrl+K command palette)
id=$(viz new "First thread")
viz send "$id" "What is in this directory?"
viz wait "$id"
viz show "$id"
viz send --attach shot.png --attach notes.txt "$id" "What is wrong here?"
viz files scr/edi                 # files whose path fits these letters, best first
viz search directory
viz remind --thread "$id" 1h30m "Check again"
viz watch                         # Ctrl-C stops watching
kill "$daemon"                    # when finished
```

`VIZ_DIR` holds the database, socket, worktrees and bot homes. Use a private directory separate from Rust viz.
`VIZ_CONFIG` overrides the path to config.toml. Choose a harness with `viz new --harness dsh "Title"` or
set `default_harness` at the top of your config if there is more than one.

## Terminal workspace

Run `viz` or `viz tui` with the daemon running. Open agents from the list, or use the switcher. Those that
need you are at the top, then those that work, then the rest, the latest used first. An agent that another one started is only there while
it works or needs you; the Session pane (Ctrl+R) of the thread that started it lists all of them. The desktop app has the same list.
Tabs and drafts belong to this terminal. Closing a tab or quitting leaves the agents running.

| Action | Keys or command |
|---|---|
| New thread in the current directory | Ctrl+N or `/new` |
| Choose the model, how hard it thinks, the mode | Ctrl+X M, Ctrl+X T; `/model`, `/effort`, `/mode` |
| Next effort | Shift+Tab |
| Start a thread on another machine | Ctrl+X O or `/machine` |
| Start it in another repository, move a thread to another machine | `/repo`, `/move` |
| Choose Here or New worktree | Ctrl+X V or `/worktree` |
| Move to another harness, or start with one | `/harness` |
| Every key that follows Ctrl+X | Ctrl+X, then look |
| Switch agent | Ctrl+X L, type a name, then Enter |
| Next thread with an open question | Ctrl+X J |
| Next, previous, close tab | Tab, Ctrl+X P, Ctrl+W |
| Write in `$VISUAL` or `$EDITOR`, copy the last reply | Ctrl+X E, Ctrl+X Y |
| Attach a file of the repository | `@` and some letters of its path, then ↑ ↓ and Enter. Esc leaves it as text |
| Paste a picture, or text | Ctrl+V |
| Commands | Ctrl+P or `/`, then ↑ ↓ and Enter. After `/` the agent's own are there too |
| Send, insert a newline | Enter, Shift+Enter or Alt+Enter |
| Tell a working agent something, once its tool is done | Enter |
| Cut it off for that instead | Enter again, with nothing written, or Ctrl+X S |
| Edit what is waiting | ↑ at the top of the prompt |
| Move by visible row, recall earlier prompts | ↑ ↓ |
| Git panel: open it, go to it, close it | Ctrl+X G, `/git` |
| Undo the last turn and its edits, redo | Ctrl+X U, Ctrl+X Z |
| Stop | Esc twice |
| Answer a question | ↑ ↓ or 1–9, Space where several fit, Enter; Tab moves between fields, Esc declines. One about a page has a link to click |
| Rename, archive, delete, search saved conversations | `/rename title`, `/archive`, `/delete`, `/search words` |
| Scroll, return to latest | PgUp / PgDn or wheel, Esc. At the top this brings in older turns |
| Show thoughts, commands, what tools put out and long changes in full, or a row each | Ctrl+T, `/details` |
| Toggle agents, session | Ctrl+B, Ctrl+R |
| Empty the prompt, quit | Ctrl+C, then Ctrl+C or Ctrl+Q |

An attachment is one piece in the prompt: the arrows step over it and Backspace takes all of it. Each can have 20 MiB, and all of a
prompt's 40 MiB, where a picture counts each time it is attached. Agents get pictures as such if they take them, and a link to the
file otherwise. In Kitty, Ghostty and others with Kitty's graphics the conversation shows the picture itself; elsewhere it stays as a pill.
Pasting works over `ssh` in terminals with Kitty's clipboard protocol (OSC 5522); others need `wl-paste` or `xclip` for pictures. Up to
1 MiB of text can be pasted.

What you send while an agent works waits until no tool is running, so nothing is cut off halfway. More messages join the one that
waits. ACP can't add to a running turn, so viz then stops it and carries on in the same session with your message. Stopping the
agent yourself puts what was waiting back in the prompt. Use `//` to start a message with a literal slash.

What the agent can be called to do is listed under `/` too, marked `(agent)`: one that takes something waits in the prompt for it,
any other is sent at once. Where both have a command of the same name viz's own runs, and `//name` calls the agent's. viz knows them
once the agent ran.

The session pane shows context, cost and how much came from the prompt cache when the agent reports them. When its context is
compacted, the conversation says so: `Context compacted  180k → 12k`. The pane also shows each plan the agent keeps, of steps or in
Markdown. In the conversation a plan is a row, and all of it with `/details`.

With `/details` a tool shows the end of what it put out, up to 80 rows, and a session that the agent started for itself shows what it said. viz
keeps the last 16 KiB of each and says when there was more. The line under the prompt counts the seconds a turn runs, and `/model` lists the
models you used last first.

The conversation opens on the latest 50 turns, or fewer if they are very long, and the session pane counts all of them. `viz show 12` does the
same, and says how to see what came before: `viz show --before 340 12`. Narrow terminals hide sidebars automatically,
and below 64 columns text goes right up to the edges. Ctrl+X lists every key.

## Worktrees

In a new thread, use Ctrl+X V or `/worktree`. Choose **Here** to share the folder, or **New worktree** to choose a base
and either **Start clean** or **Copy uncommitted work**. Sending the first prompt creates the worktree. The title
“Fix login retry” gives the branch `fix-login-retry`, then `fix-login-retry-2` if that name is taken.

```sh
viz branches
viz new --worktree "Fix login retry"
viz new --branch fix/retry --base release --copy-uncommitted "Retry on timeout"
viz new --on laptop --worktree --copy-uncommitted "Finish the tests"
```

New branches start at HEAD unless you choose a local branch with `--base`. Viz remembers the base branch in
`branch.<name>.gh-merge-base`. With `--branch` you can also use an existing free branch, which keeps its own base.

Copying brings over the current files as unstaged edits, with the [snapshot limits](#what-changed) below. Your files,
index and stash stay as they are. If the base and your edits changed the same file differently, viz refuses the copy.
With `--on laptop`, both the base and the edits come from the checkout on the laptop. Use `--dir` to name a specific
checkout there. To take work from here to another machine, [move its thread](#other-machines).

To run a command after creating each worktree and copying any edits, put its program and arguments at the top of
**viz's own `config.toml`** on the machine that runs the thread. This example creates a build directory.

```toml
worktree_setup = ["mkdir", "-p", "build"]
```

The daemon runs it in the new worktree before the first prompt. Viz never reads setup commands from the repository.
Choose a command safe to run in an untrusted checkout. Everything else goes on while it runs. If it fails, or takes longer than
`worktree_setup_timeout` (`"2m"` unless you say otherwise), viz reports what it said and takes the worktree and its new branch away
again. A branch that was there before stays.

## What changed

In a Git repository, viz compares the files before and after every tool call. What changed shows under the call as a diff,
whether an editor, `sed`, `jq` or a Python script did it. Long diffs are cut at 40 lines until `/details`.

Snapshots are trees in the repository's own object store, kept from Git's cleaning by `refs/viz/<thread>/<turn>/start` and
`end`. Your index, stash, branches and log are never touched, and clones and ordinary pushes leave them out. Ignored files,
new files over 2 MB and repositories inside the repository aren't included. Agents that share a folder see each other's edits
in their diffs; give each its own branch with `viz new --branch` to keep them apart.

Every agent is told that it runs in viz, as which thread, and how to have other agents work for it. Harnesses that take a
system prompt over ACP, such as Claude and Codex, get it there. Others read it above the first prompt of a session.

## Review

Ctrl+X G opens the Git panel beside the conversation. It shows the branch and what it goes into, how many commits there are to push
(`↑`) or pull (`↓`), the files that changed, and at the bottom the next step, or why there is none.

← → choose what to compare: the whole **branch**, what is **uncommitted**, the **thread** since it began, or its last **turn**. It opens on the
branch in a worktree, and on the thread in a shared folder. There a thread's changes include those of others; a turn's own do
too while it ran.

↑ ↓ go from file to file and show the diff of each. Enter goes into it, to move from line to line, and Enter again back out. Under the
files of a branch are its commits, and Enter shows only that one. Tab puts the line, or whatever is selected with the mouse, into the
prompt with its file and number. Write what you think under it, quote as many as you like, and send it like any other message.
`f` gives the panel the whole width and takes it back. Esc returns to the prompt and leaves the panel open, Ctrl+X G closes it, and
Ctrl+R brings back the session pane. Below 100 columns it takes the place of the conversation.

**Committing.** A `✓` marks the files that go into the next commit: at first every one that isn't committed, and Space changes that. `c` puts
the prompt box to work as the commit's message, and Enter commits. `d`, or Ctrl+D while you write, has the thread's harness write the message
in a session of its own. You always see it before it is used, it never takes the
place of what you wrote meanwhile, and the thread never hears of it. Esc goes back to what was in the box, and
keeps the message for later. Files are committed whole. What you staged yourself stays staged, and your hooks run: what one says when it
refuses is shown in place of the diff.

Whatever the panel showed, it turns to what is uncommitted when you begin a commit, so you see every file that goes along.

`p` pushes, or pulls when others were first. The first push sets the upstream. viz never forces one, and only pulls what is a plain
fast-forward onto files that are as in the last commit, staged or not. `g`, or a click on the bottom line, does whatever is next. All of these are refused if the branch or the files changed since
you looked, or while an agent works in that folder. The panel looks again when something happens in the folder, and on a key press if it last
looked over five seconds ago. When it opens it asks the remote what is new, once a minute at most.

```console
viz diff "$id"                 # since the thread began, as a patch
viz diff "$id" --uncommitted   # or --branch, --commit ID, --turn TURN
viz checkout "$id"             # branch, base, commits to push or pull, the next step and the commits
viz checkout --fetch "$id"     # the same, after asking the remote what is new
viz commit "$id" -m "Say what it does" src/login.blood   # or --all
viz draft-commit "$id" --all   # have the harness suggest a message
viz push "$id"
viz pull "$id"
viz land "$id"                 # squash into the local base
viz land --keep-commits "$id"  # fast-forward or make a merge commit
viz clear "$id"                # remove a clean, integrated worktree and its local branch
viz draft-pr "$id"             # print a suggested title and description
viz pr "$id"                   # draft, push if needed and open a GitHub pull request
viz pr --draft --title "Fix login retry" --body "Retry once on timeout." "$id"
```

`viz checkout` prints a word after `seen`. With `--seen WORD` these refuse if anything changed since then, and otherwise they take the folder
as it is.

**Landing.** Press `m` for a squash or Shift+M to keep the commits. Use `viz land -m "Message" "$id"` to supply a message.
Viz uses the local branch named by `branch.NAME.gh-merge-base` (set by `--base`). Without that setting it looks for
`main` or `master`. It checks for conflicts before writing files. If there are conflicts, Enter asks the agent to resolve
them in the working branch. After a squash, landing again brings over the commits made since that squash.

**Cleanup.** Press `x` to remove a linked worktree, or `g` when the panel offers cleanup after a merge. Plain cleanup
requires a clean worktree without ignored files or other active conversations. Git history or a squash recorded by viz
must show that the branch tip reached the base. Matching files alone are insufficient. Shift+X opens a confirmation
with the path, branch, file status and affected threads. The CLI equivalent, `viz clear --force "$id"`, can discard
unmerged commits, edits and ignored files, including secrets such as `.env`. Base branches are protected.
Surviving conversations move to the main checkout with their history intact. Their next turns start new harness
sessions and undo and redo stop at the move. When deleting the last thread, you can also choose to keep the worktree.

**Pull requests.** Install and authenticate `gh` on the machine running the thread. Press `r` to review and edit
a suggested title and description, or Shift+R to open a draft PR. Ctrl+D asks for another suggestion. Enter publishes.
The CLI opens the PR immediately, so use `viz draft-pr` first to preview the text. Viz checks the branch, files and base
again before publishing. The panel and `viz checkout` show the last known PR and checks while viz refreshes them in
the background. A failed refresh leaves the previous result visible.

## Undo

`viz undo "$id"` takes back a thread's last turn, and `--from TURN` everything since that turn. Only files those turns changed
go back, each to how it was before the first of them. If you edited one of these files too, that edit goes with it, and
`viz redo "$id"` brings everything back until the thread's next turn. Redo is refused if it would lose an edit made after the
undo. The next prompt starts a fresh session that is told what is left of the conversation. What a turn did outside the
repository's files, or to files Git ignores, isn't undone.

## Models and harnesses

The line under the prompt shows how the agent is doing, what the next turn runs with, and how much of its context is used:
`● Claude Code · Opus 5.6 · High · Build` and `42% / 200k`. A choice is kept for the thread, takes effect with its next
turn, and is where new threads start. viz learns what a harness offers when it first runs.

```sh
viz harnesses                                      # configured harnesses
viz settings "$id"                                 # what there is to choose
viz new --harness dsh --model flash --effort high "Small fix"
viz set "$id" --model pro                          # any part of a name that fits only one
viz set "$id" --harness codex                      # carries on there
viz rename "$id" "Better title"                    # rename, archive, or remove a thread
viz archive "$id" && viz archive --undo "$id"
viz delete "$id"
```

A thread can move between harnesses. Each keeps its own session. The handoff includes the first request and as many recent
turns as fit in 48 KB, with command outcomes and changed files. A bot's `harness` is only where it starts.

A preset supplies defaults for `viz new --as flash "Small fix"`. Set any of these fields in the config on the machine
that will run the thread. An explicit flag such as `--effort high` overrides that field. Use `options` for other keys
listed by `viz settings`.

```toml
[presets.flash]
harness = "dsh"
model = "flash"
effort = "low"
mode = "build"
```

Use `viz wait 12 14 --brief` to see both results once each turn ends or asks a question. Add `--any` for the first one.
`viz stop --tree 12` stops the thread and its descendants and prints queued follow-ups by thread.
The session pane, `viz show` and `viz threads` show reported costs. The tree total uses each thread’s latest context report
once, skips missing costs and keeps currencies separate.

An agent that nobody is using stays running for 15 minutes, so that the next prompt starts at once. After that its session is
picked up again from where it was. `idle_timeout` changes that, for every harness or for one:

```toml
idle_timeout = "10m"

[harnesses.claude]
name = "Claude Code"
command = ["claude-agent-acp"]
idle_timeout = "1h"
```

At most eight wait like that. When there are more, the one unused for longest goes first.

## Usage limits

If you use a harness with a subscription, viz shows how much of its 5-hour and weekly limits is used, at the foot of the agents and with
`viz limits`:

```console
$ viz limits
claude	5h 42%, resets 2027-01-15 09:00:00	7d 18%, resets 2027-01-19 12:00:00	as of 2027-01-15 06:58:12
codex	5h 88%	7d -	as of 2027-01-15 06:58:13
agy Gemini	5h 12%, resets 2027-01-15 09:30:00	7d 40%, resets 2027-01-18 00:00:00	as of 2027-01-15 06:58:15
```

The daemon asks the providers when it starts and every five minutes after that, so nothing ever waits for them. These are their own
numbers; a `-` means that the provider said nothing of that window. One that can't be reached keeps the numbers it gave last, and `viz logs`
says why. viz knows Claude, Codex, OpenCode Go and Antigravity, which counts its groups of
models apart. It only asks about those that you have a harness for, called or running `claude`,
`codex`, `opencode` or `agy`, and with the login which that program keeps on this machine. To have it ask nobody:

```toml
usage_limits = false
```

## Other machines

A thread can work on another computer that runs viz. Name it in the config, as `ssh` knows it:

```toml
machines = ["laptop"]
```

```sh
id=$(viz new --on laptop "Run the slow tests")             # in laptop's checkout of this repository
viz new --on laptop --dir /home/me/project "Fix the build" # or anywhere, by its whole path
viz send "$id" "Run them, and fix what fails"              # from here on it is a thread like any other
viz wait "$id"
viz repos --on laptop                                      # where threads have worked over there
```

Every thread on `laptop` is listed here among yours, also those started over there, and you can open, prompt, rename or
archive any of them. `viz threads` calls their harness `claude@laptop`. While `laptop` can't be reached they stay listed, as
offline. Take it out of the config, and they go from this list but not from `laptop`. Name only other machines there, and on
`laptop` you can name this one.

In the terminal workspace, `/machine` or Ctrl+X O picks where the next thread runs. The harnesses and models to choose from
are then the ones that machine has; `viz settings --on laptop` lists them. `/repo` picks one of its repositories. Agents can use `--on` too, and the threads they
start are listed under them.

viz on `laptop` runs the agent and keeps its files, conversation and undo history. The viz here lists the thread, passes on
what you ask and shows what comes back, so a lost connection never stops an agent. A stop that can't be delivered is
delivered once it can. A new thread starts from what is over there, not from your files here. The checkout is found by its
Git origin, among the repositories threads have worked in over there. `viz search` and `/search` look through every machine's
history and say which ones they couldn't reach. So does `viz timers`, where `3@laptop` is timer 3 of `laptop`: `viz forget
--on laptop 3` cancels it.

`viz move` or `/move` has a thread carry on elsewhere, with all that was said, its reminders and its work:

```sh
viz move "$id" laptop                            # into laptop's checkout of the same repository
viz move --dir /home/me/project "$id" laptop     # or into this one
```

`laptop` gets a new worktree with the thread's branch, the commits nobody pushed, and what isn't committed, staged or not.
Ignored files stay behind. If a branch of that name is there already, the new one is called `<branch>-moved`. The thread
keeps its number here. The agent starts a new session and is told what was said before. Turns from before the move can't have
their edits undone any more. Your folder here stays as it was, so delete it once you no longer need it. `laptop` needs a
harness of the same name. A thread can't move while it works or while viz does something in its folder, and one whose commits
and edits come to more than 96 MiB can't move at all. One that moves back to where it was has its old number there. If the
connection breaks halfway, viz finds out whether the thread arrived and sends it again if not. Until then you can't use the
thread, so don't take `laptop` out of the config meanwhile.

`laptop` is whatever `ssh laptop` reaches, so keys, users, ports and trust stay in your `~/.ssh/config`, and viz opens no port of
its own. The name keeps to letters, digits, `-` and `_`. It needs a key that works without a password prompt, and over there `viz`
on the `PATH` with its daemon running. Both must be builds that speak the same protocol, or they say so.

## Theme

viz paints with a [Base16](https://github.com/tinted-theming/home) scheme, read from `theme.toml` beside the config file when
the TUI starts:

```toml
base00 = "#111112"  # background
base01 = "#1b1b1d"  # sidebars, tabs, the prompt
# ... all sixteen, to base0F
```

Without the file it uses its own colours. Changing it never restarts the daemon. With Stylix and the Home Manager
module there is nothing to do: the file follows your scheme. `programs.viz.theme` sets another one, or `null` for viz's own.

## Herdr

Inside a [Herdr](https://herdr.dev) pane, the terminal workspace reports `working`, `blocked` or `idle` for the threads in
its tabs and their children, and lets go of the pane when it closes. There is nothing to set up.

## Bots

A bot is a named thread with a home and one conversation across viz and Discord. Add this to the example config
and restart the daemon. Omit the Discord table to use the bot entirely inside viz.

```toml
[bots.ava]
harness = "dsh"
instructions = "You are Ava. You look after the build."
schedule = [{ name = "morning", cron = "0 9 * * *", prompt = "What broke overnight?" }]

[bots.ava.discord]
token = { file = "/run/secrets/ava" }
users = ["198273645091827364"]
channels = ["1319482207996870718"]
```

Each connected bot uses its own Discord app with Message Content Intent enabled. Server messages need both
an allowed user and an allowed channel. DMs require an allowed user. Tags and replies wake the bot even with
the reply ping off. Other messages from you wake it if it spoke in the previous five messages. Other viz bots
can tag or reply to it. After twenty consecutive bot messages the bots wait for a person.

A bot's thread reads like a chat. It shows your messages, what the bot sends you with `viz say`, and a dim row for each thing it
heard or did elsewhere. Everything else it writes is a note to itself: Ctrl+T (`/details`) shows that too, with its tools and
changes. A bot that ends its turn without answering you is reminded once. All its actions are commands in its harness environment.

| Command | Effect |
|---|---|
| `viz say "On it"` | Write to you in viz |
| `viz message ben "Can you check?"` | Send a native message to another configured bot |
| `viz discord reply CHANNEL MESSAGE "On it"` | Reply to a Discord message |
| `viz discord send CHANNEL "Thanks @ben"` | Post and mention Ben on Discord |
| `viz discord react CHANNEL MESSAGE 👍` | React with a Unicode emoji or custom `name:id` |
| `viz discord read CHANNEL --last 20` | Read channel history, oldest first |
| `viz search build` | Search saved prompts and entries, on every machine |

Messages to a busy bot wait in SQLite. When the daemon stops, queued and running work remains in the
transcript as interrupted turns. You choose which ones to retry.

Use Discord's own numeric IDs. `viz show` includes the source, channel and message links. Quotes and requested
history can include strangers' words, marked as untrusted. Only give trusted people access to a bot that runs
commands on your machine. Discord has been tested against the local fake. Blood's TLS is still unaudited.

## Home Manager

Import `inputs.viz.homeModules.default` in your home configuration.

```nix
programs.viz = {
  enable = true;
  settings.harnesses.dsh = {
    name = "DeepSeek Harness"; # what viz shows; without it, `dsh`
    command = [ "dsh" "--profile" "acp" ];
  };
};
```

This installs the CLI, sets `VIZ_DIR` and `VIZ_CONFIG`, and runs `viz.service` at login.
Set `programs.viz.server.enable = false` to start the daemon yourself. The defaults use
`$XDG_STATE_HOME/viz/workspace` and `$XDG_CONFIG_HOME/viz/config.toml`. On systems with ephemeral homes,
persist the new state directory. Reference secrets by file or environment variable.

Use top-level `settings.harnesses` with an argument list for each command. Start with a fresh database.

## Logs

`viz logs` prints the last 50 lines the daemon wrote about itself, and `viz logs 22 --last 200` those about thread 22: when its
turns started and ended, each time it was asked to stop, and what its harness did about it. It works while the daemon is down.
Prompts and answers are not logged, but errors are, in the words of whatever failed.

The lines are JSON in `$VIZ_DIR/logs/daemon.jsonl`, kept to about 32 MB in all. Those of `info` and above also go to stderr, so
`journalctl --user -u viz` has them. `VIZ_LOG` picks what is logged: `info,viz=debug` is the default, and `warn,viz.turn=trace`
would be only problems, and everything about turns. The parts are `viz.daemon`, `viz.turn`, `viz.harness`, `viz.git`,
`viz.machine` and `viz.bot`.

## Preview and test

`just tui` opens a private workspace with a scripted agent and sample conversations.
It builds viz and the agent if they changed, and starts with fresh data.
`just tui --capture 140 34` prints a frame. Add keys such as `C-p` after the dimensions,
or set `ANSI=1` for colour. `src/daemon/stories/terminal_tests.blood` tests what only a real terminal shows.


Run `just gate` in the dev shell, or `just gate-deep` for sanitizers and more seeds.
It needs no credentials. `just gate-deep` also asks the real Discord if the main checkout has a `.discord-test/`, which Git ignores,
with the tokens of two test bots in `ava.token` and `ben.token`, and in `channel` the id of a channel both can write in. The [Discord library](pkg/discord/README.md) also provides an in-memory client.
