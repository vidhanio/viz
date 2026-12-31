# viz

A persistent workspace for coding agents, written in [Blood](https://github.com/anomalyco/blood).
Use the native desktop app (`viz desktop`), terminal UI (`viz`), and CLI against the same daemon.

## Try it

On Linux, `nix build` produces `result/bin/viz`, with the compiler from
[blood-nix](https://github.com/grisetio/blood-nix). In the dev shell you can also run
`blood build viz.main -o ./viz`. Downstream flakes should keep viz’s `blood-nix` pin unless their compiler supports the Blood version in `package.lock`.

This example assumes `dsh` is installed for ACP; viz finds it on `PATH`.

```sh
nix build
export PATH="$PWD/result/bin:$PATH"
unset VIZ_STATE VIZ_CONFIG VIZ_THREAD
export VIZ_STATE="$(mktemp -d "$HOME/viz-try.XXXXXX")"
export VIZ_CONFIG="$VIZ_STATE/config.toml"
viz daemon run &
daemon=$!
```

Once the daemon starts, use the same shell to try a thread. Keep the daemon running for reminders and bots.

```sh
viz                               # opens the terminal UI, Ctrl+Q returns to the shell
viz desktop                       # opens the native Blood desktop app (Ctrl+P command palette)
id=$(viz thread new "First thread")
viz send "$id" "What is in this directory?"
viz wait "$id"
viz show "$id"
viz send --attach shot.png --attach notes.txt "$id" "What is wrong here?"
viz list
viz search directory
viz timer add --thread "$id" 1h30m "Check again"
viz run "Run the tests"           # a new thread, its answer, and an exit status that says how it went
kill "$daemon"                    # when finished
```

`VIZ_STATE` holds the database, socket, worktrees and bot homes, defaulting to `$XDG_STATE_HOME/viz` (or
`$HOME/.local/state/viz`). Use a private directory separate from Rust viz. `VIZ_CONFIG` overrides the path to config.toml,
which defaults to `$XDG_CONFIG_HOME/viz/config.toml` (or `$HOME/.config/viz/config.toml`). With `dsh` on `PATH`, viz finds
it on its own. Write a
`[harnesses.<id>]` entry to pin its command or add a harness; choose one with `viz thread new --harness dsh "Title"` or
`viz thread new --model dsh/flash "Title"`, or set `default_harness` at the top of your config if there is more than one.

## Commands

Use `viz --help` for the main commands and `viz git --help` or `viz git diff --help` for a group or a single action.

```text
viz run | send | read | react | wait | show | stop | answer | search | list | usage
viz thread   new | rename | archive | delete | set | move | remove-worktree
viz queue    list | edit | send-now
viz git      status | diff
viz project  list | add | rename | move | remove
viz bot      list | new | pause | wipe | connect | disconnect | reconnect | delete
viz timer    add | list | delete
viz daemon   run | logs
```

Open a client with `viz`, `viz tui` or `viz desktop`. Both name their commands as the shell does, so `/thread archive` is
`viz thread archive`. Use `viz completions` for shell setup.

A command that takes a thread takes its number, or the name of a bot or a project. `viz show ava` reads what ava said, and
`viz send Atlas "What's left?"` writes to the lead of Atlas. `viz wait ava 7 --any` returns when either finishes or needs an answer.

## Terminal workspace

Ctrl+P or `/` finds commands by name or description. The palette shows shortcuts. Use ↑ and ↓ to select a
command and Enter to run one. Quitting leaves agents running. On desktop, use **Find in thread** in the thread menu to search only the open conversation.

| Action | Keys or command |
|---|---|
| Show or hide projects and thread details | Ctrl+B and Ctrl+R |
| Start a thread | Ctrl+N or `/thread new` |
| Review changes | Ctrl+G or `/git status` |
| Search conversations | Ctrl+F or `/search words` |
| Quit | Ctrl+Q |
| Switch threads or find the next question | `/list` or `/next-question` |
| Choose a harness, model, effort or mode | `/thread set`, `/effort` or `/mode` |
| Cycle through reasoning levels | Shift+Tab |
| Choose where to work | `/machine`, `/project list` or `/worktree` |
| Move a thread to another machine | `/thread move` |
| Go back to the thread before | Tab, Ctrl+Tab or `/previous` |
| Use an external editor or copy the last reply | `/editor` or `/copy` |
| Attach a file | Type `@` and part of a path, then press Enter |
| Paste text or an image | Ctrl+V |
| Send a prompt, also to a working agent | Enter |
| Queue a prompt until the agent is done | Alt+Enter |
| Insert a newline | Shift+Enter |
| Send a waiting message now | Enter with an empty prompt or `/queue send-now` |
| Edit what is waiting | ↑ at the start of the prompt or `/queue edit` |
| Stop a turn | Esc twice |
| Answer a question | ↑ ↓ or 1–9, Space to select, Tab to change fields, Enter to submit, Ctrl+D to decline |
| Leave a question for later | Esc, then Alt+Q to return (Tab also works on desktop) |
| Navigate projects, conversation actions or thread details | Alt+B, Alt+T or Alt+R, then ↑ ↓ and Enter. Esc returns to the prompt. |
| Manage a thread | `/thread rename title`, `/thread archive` or `/thread delete` |
| Scroll and return to the latest turn | PgUp, PgDn or wheel, then Esc |
| Show or hide tool output | Ctrl+O, or click one |
| Show or hide thinking | Ctrl+T, or click one |
| Copy selected text | Ctrl+C |
| Clear an unselected prompt | Ctrl+C (quits if the prompt is empty) |

Drag across text to select, double-click a word or triple-click a line. Press Ctrl+C to copy the selection.
Shift-click extends the selection in the desktop app and in terminals that pass the click through to viz.
On desktop, right-click a message, thread, bot or project heading for actions. A project's menu acts on the lead.

Esc leaves a question above the prompt so you can keep writing. Click the question or press Alt+Q to return.
On desktop, Tab also returns to the question. Ctrl+D declines the open question.

The arrow keys step over an attachment and Backspace removes it. Each attachment can be up to 20 MiB.
A prompt can hold up to 40 MiB of attachments. Attaching the same picture twice counts twice. Agents get pictures as such if they take them, and a link to the
file otherwise. In Kitty, Ghostty and others with Kitty's graphics the conversation shows the picture itself; elsewhere it stays as a pill.
Pasting works over `ssh` in terminals with Kitty's clipboard protocol (OSC 5522); others need `wl-paste` or `xclip` for pictures. Up to
1 MiB of text can be pasted.

A working agent hears what you send right away, usually after the tool it is running, and goes on with it in the same turn.
Alt+Enter leaves the turn alone and queues the message for after it. Above the prompt you see what waits. If a harness cannot take a message during a turn, the message waits for the next turn.
Stopping the agent puts what you had waiting back in the prompt. Use `//` to start a message with a literal slash.

The slash menu also lists commands supplied by the agent. Select a command to send it or fill in its arguments.
If the agent and viz use the same command name, `/name` runs the viz command and `//name` sends the agent command.

On wide terminals the Session pane opens beside the conversation. It shows the thread's state, folder and branch,
context, subscription limits, costs, unfinished plans, subagents and background work. A Markdown plan stays until the agent drops it.
When context is compacted, the conversation shows how much changed, for example `Context compacted  180k → 12k`.
The conversation also has a row for what happened to the thread itself: another harness (`Handed off from Claude Code · Opus 5.6 · High · Build to
Codex · 6.3 Astra · Low · Build`), another model or effort (`Changed from Opus 5.6 · High to Sonnet 5.6 · Low`), another mode, a move to another machine, and a session that the harness lost. What you try between two turns
isn't listed, only what the next turn runs with.
When a harness reports background terminals or tools, the session pane lists them under **Background** below **Subagents**, with
how long each has run and a way to stop it where the harness allows that; the section stays hidden when nothing runs or the harness
doesn't report it. Detached subagents stay in **Subagents** while running. The daemon keeps listening to shelved harnesses between
turns so background updates arrive as they happen and unprompted agent output opens its own turn rather than being filed under a
later one. Before it writes a prompt to a warm session it reads what the harness already wrote, so a whole unprompted turn waiting
in the pipe is not taken for work on the new prompt.
Under **Background**, **Scheduled** lists the open thread's reminders and repeating timers, one row each: when each is due, what it
says on one line, and a way to cancel it; it stays hidden when there are none. The list updates when a timer is set, fires or is forgotten, in this client or another.

In the conversation, a plan takes one row. Consecutive successful tools with no file changes share a row.
Ctrl+O opens them in full.

With Ctrl+O a tool shows the end of what it put out, up to 80 rows, and a session that the agent started for itself shows what it said. viz
keeps the last 16 KiB of each and says when there was more. The Working line counts the seconds a turn runs.
Running marks turn together while in view. With `BLOOD_TERM_GLYPHS=ascii` they stay still as `*`.
The model picker (`/thread set`) lists the models by harness, the pairs used last first.

The conversation opens on the latest 50 turns, or fewer if they are very long, and the session pane counts all of them. `viz show 12` does the
same, and says how to see what came before: `viz show --before 340 12`. Narrow terminals hide sidebars automatically,
and below 64 columns text goes right up to the edges. Ctrl+P lists commands and shortcuts.

## Worktrees

In a new thread, use `/worktree`. Choose **Here** to share the folder, or **New worktree** to choose a base
and either **Start clean** or **Copy uncommitted work**. Sending the first prompt creates the worktree. The title
“Fix login retry” gives the branch `fix-login-retry`, then `fix-login-retry-2` if that name is taken.

```sh
viz thread new --worktree "Fix login retry"
viz thread new --branch fix/retry --base release --copy-uncommitted "Retry on timeout"
viz thread new --on laptop --worktree --copy-uncommitted "Finish the tests"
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
whether an editor, `sed`, `jq` or a Python script did it. Long diffs are cut at 40 lines until Ctrl+O.

Snapshots are trees in the repository's own object store, kept from Git's cleaning by `refs/viz/<thread>/<turn>/start` and
`end`. Your index, stash, branches and log are never touched, and clones and ordinary pushes leave them out. Ignored files,
new files over 2 MB and repositories inside the repository aren't included. Agents that share a folder see each other's edits
in their diffs; give each its own branch with `viz thread new --branch` to keep them apart.

Every agent is told that it runs in viz, as which thread, and how to have other agents work for it. Harnesses that take a
system prompt over ACP, such as Claude and Codex, get it there. Others read it above the first prompt of a session.

## Agents and scripts

`viz run "prompt"` starts a thread and gives it the prompt. In a shell or a regular agent it prints the thread number
to stderr, waits and prints the answer. It takes `viz thread new`'s options and `--timeout 10m`. With `--detach` or inside
a [bot](#leads-and-bots), it prints the thread number to stdout and returns immediately.

```sh
viz run "Fix the login test"
viz run --worktree --detach "Try the other parser"    # prints the thread's number
git diff | viz run -                                  # `-` reads a prompt from stdin
```

`viz run` and `viz wait` return these exit codes.

| Code | Result |
|---|---|
| 0 | The turn finished or the detached thread started. |
| 1 | The request failed. |
| 2 | The command line is invalid. |
| 3 | A question needs an answer. |
| 4 | The turn failed, was cancelled or was interrupted. |
| 124 | The wait timed out. The agent is still working. |

In an agent’s shell the default timeout is 100 seconds. Use `viz wait 7` to continue waiting or `--timeout 10m`
to choose a longer wait. An open question includes a `viz answer` command with an example response.

A thread made from an agent's shell is a child of that agent's thread, as `VIZ_THREAD` says which one that is.

Attachments are kept as files under their SHA-256. One that nothing mentions any more is deleted a month after it last arrived.

Lists have a header and columns separated by two spaces. A dash marks missing data.
Records use one `key  value` pair per line. Conversations use Markdown.
`viz thread new` and `viz run --detach` print the thread number alone, so a shell can capture the number directly.

`viz send 7 "Also check mobile"` steers a running turn, and `viz send --queue 7 "Then update the docs"` waits for it to end.
`viz queue list 7` shows what waits, with a number for each message. `viz queue edit 7` takes back and prints what you wrote, and
`viz queue send-now 7` has the running turn hear the first one after all. Add a message's number to pick just that one.

## Review

Ctrl+G opens the Git panel beside the conversation. It shows the branch and what it goes into, the files that changed, and at the
bottom what isn't committed, merged or pushed yet. viz only looks: agents commit, push and merge with `git`, and so can you.

← → choose what to compare: the whole **branch**, what is **uncommitted**, the **thread** since it began, or its last **turn**. It opens on the
branch in a worktree, and on the thread in a shared folder. There a thread's changes include those of others; a turn's own do
too while it ran.

↑ ↓ go from file to file and show the diff of each. Enter goes into it, to move from line to line, and Enter again back out. Under the
files of a branch are its commits, and Enter shows only that one. Tab puts the line, or whatever is selected with the mouse, into the
prompt with its file and number. Write what you think under it, quote as many as you like, and send it like any other message.
In the terminal, type part of a path to filter the files. Enter keeps the filter and returns to the list.
Esc clears the filter, then returns to the prompt. Ctrl+G closes the panel and Ctrl+R shows thread details.
Below 100 columns the panel takes the place of the conversation.

| Git panel action | Terminal shortcut |
|---|---|
| Switch between unified and side-by-side diffs when space allows | Alt+S |
| Toggle the full diff for a long file | Alt+A |
| Remove the worktree | Alt+X |
| Toggle full width | Alt+F |

The panel looks again when something happens in the folder, and on a key press if it last looked over five seconds ago.

```console
viz git status "$id"                 # Show the branch, what isn't committed and recent commits
viz git diff "$id"                   # Print a patch since the thread began
viz git diff "$id" --uncommitted     # Or use --branch, --commit ID or --turn TURN
viz thread remove-worktree "$id"     # Remove the worktree it works in
```

Press Alt+X to remove a thread's worktree. If that would delete files that aren't committed, viz names them and asks first. The branch goes
along only if its base has all of its commits, so no commit is ever lost. The threads that worked there go on in the project's own
folder, with their history. Deleting the last thread in a worktree offers to remove that too.

## Models and harnesses

The line under the prompt shows how the agent is doing, what the next turn runs with, and how much of its context is used:
`● Claude Code · Opus 5.6 · High · Build` and `42% / 200k`. A choice is kept for the thread, takes effect with its next
turn, and is where new threads start. In the desktop app, harness and model are one selector; in the terminal `/thread set` picks both.
The desktop selector also has the effort: a slider under the models sets how hard the chosen one thinks.
Switching model keeps the effort when the new model offers it, and otherwise uses its default. A choice the target does not
offer is refused.

Each machine asks its configured harnesses, then those it found on `PATH`, what they offer in the background after the
daemon starts: the default harness first, configured ones before detected ones, and at most two at once, without delaying
startup. Probes end at once, never send a prompt, and are killed after a time limit. The catalogue is kept in memory and
refreshed on a config reload or when a session shows different options. Failed probes retry with backoff up to one hour.
Pickers open from it at once; what depends on the folder or model is corrected when a session answers.

```sh
viz thread set "$id"                            # Show settings and choices
viz thread new --harness dsh --model flash --effort high "Small fix"
viz thread new --model dsh/astra "Small fix"    # Choose the harness and model together
viz thread set "$id" --model pro                # A unique part of the name also works
viz thread set "$id" --model dsh/pro
viz thread set "$id" --harness codex            # Continue with another harness
viz thread rename "$id" "Better title"
viz thread archive "$id"
viz thread archive --undo "$id"                 # Restore an archived thread
viz thread delete "$id"
```

A thread can move between harnesses. Each keeps its own session. The handoff includes the first request and as many recent
turns as fit in 48 KB, with command outcomes and changed files. Bots and leads use the same thread settings.

On the daemon's `PATH`, viz finds the harnesses it knows: Claude Code (`claude-agent-acp`), Codex (`codex-acp`),
OpenCode (`opencode acp`, else `opencode2 acp`), Oh My Pi (`omp acp`), Pi (`pi-acp`), DeepSeek Harness
(`dsh --profile acp`), Antigravity (`agy acp`), Gemini CLI (`gemini --acp`), Cursor (`cursor-agent acp`), Amp
(`amp-acp`), Goose (`goose acp`), GitHub Copilot (`copilot --acp`), Qwen Code (`qwen --acp`) and Kimi (`kimi acp`).
A configured harness replaces a detected one only when their ids match. Set `detect_harnesses = false` to use
only the config. With no `default_harness`, viz picks the sole configured harness. If there are no configured
harnesses, viz picks the sole detected one.

Detected harnesses get a built-in icon when available and no subscriptions. For a configured harness, choose
`claude`, `openai`, `opencode`, `pi`, `oh-my-pi`, `deepseek` or `antigravity`. Omit `icon` for a letter tile.
A harness can run one program and use another service.

```toml
[secrets]
opencode = "/run/secrets/opencode"

[usage.opencode-go]
token = "opencode"

[harnesses.claude-deepseek]
name = "Claude Code (DeepSeek)"
command = ["claude-agent-acp"]
icon = "deepseek"
usage = ["opencode-go"]
env.ANTHROPIC_API_KEY.secret = "opencode"
```

Each name in `[secrets]` points to a file. Use the name for a token or a harness environment variable.
viz strips one trailing newline. Keep the contents out of the config.

A preset supplies defaults for `viz thread new --as flash "Small fix"`. Set any of these fields in the config on the machine
that will run the thread. An explicit flag such as `--effort high` overrides that field. Use `options` for other keys
listed by `viz thread set THREAD`.

```toml
[presets.flash]
harness = "dsh"
model = "flash"
effort = "low"
mode = "build"
```

Use `viz wait 12 14 --brief` to see both results once each turn ends or asks a question. Add `--any` for the first one, and
`--timeout 5m` to stop waiting for them.
`viz stop --tree 12` stops the thread and its descendants and prints queued follow-ups by thread.
The session pane, `viz show` and `viz list` show reported costs. The tree total uses each thread’s latest context report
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

At most eight idle sessions wait like that, and up to eight more stay running (for up to 24 hours) while they have background work.
When either group is full, the one unused for longest goes first. Move and delete end a thread's session and its background work.

## Usage limits

`viz usage` lists every enabled subscription, the harnesses that use it and the latest limits. Times are local.

```console
$ viz usage
OpenCode Go  harnesses: claude-deepseek
  5h  42% used  resets 2027-01-15 09:00:00  updated 2027-01-15 06:58:12
  7d  18% used  resets 2027-01-19 12:00:00  updated 2027-01-15 06:58:12
```

The daemon checks each enabled section at startup and every five minutes. Omit all usage sections to skip
these checks. Restart the daemon after changing a section. The example above enables OpenCode Go, which
requires a named token. These are the other sections and their default folders or program.

```toml
[usage.claude]
folder = "~/.claude"

[usage.codex]
folder = "~/.codex"

[usage.antigravity]
command = "agy"
enabled = false
```

Claude reads `.credentials.json` and Codex reads `auth.json` in the chosen folder. Antigravity runs
`agy usage --json` when enabled. Each section defaults to `enabled = true`.

Thread details show subscriptions in the order of the harness's `usage` list. Each entry needs a section.
Disabled entries stay hidden. In the terminal, **Context** shows tokens used, capacity and percentage used
(`73k / 200k · 36%`). **Limits** lists each window, the percentage used and the time until reset when known
(`5h  42% used  ↻2h 5m`).
Ahead of pace means usage exceeds elapsed time by more than five percentage points. If a check fails,
viz shows the reason under Unavailable and keeps the last reading.

## Other machines

A thread can work on another computer that runs viz. Name it in the config, as `ssh` knows it:

```toml
machines = ["laptop"]
```

```sh
id=$(viz thread new --on laptop "Run the slow tests")
viz send "$id" "Run the tests and fix any failures"
viz wait "$id"
viz project list --on laptop
viz thread new --on laptop --dir /home/me/project "Fix the build"
```

`viz list` includes the threads, bots and leads on `laptop`, numbered like `laptop:12`. You can open, prompt, rename or archive them
as if they were here. They belong to `laptop`, and nothing of them is stored on this machine. While `laptop` can't be reached they
aren't listed, and both clients and `viz list` say that it is offline.

Use `/machine` to choose where the next thread runs. The model picker shows that machine’s harnesses and models.
Use `/project list` to choose a project. Agents can also start child threads with `--on`.

The remote daemon runs the agent and keeps the files and conversation. If the connection drops,
the agent keeps working. Check the thread when the machine reconnects. By default viz looks for a
project with the same Git origin on the remote machine. Use `--dir` for an explicit path.

`viz search` and `/search` include every machine and report any that are unreachable. The machine column
in `viz timer list` identifies the host. Use `viz timer delete --on laptop 3` to cancel timer 3 on `laptop`.

`viz thread move` or `/thread move` transfers a thread, including the conversation, timers and work.

```sh
viz thread move "$id" laptop                            # into the same project on laptop
viz thread move --dir /home/me/project "$id" laptop     # or into this one
```

`laptop` gets a new worktree with the thread's branch, the commits nobody pushed, and what isn't committed, staged or not.
Ignored files stay behind. If a branch of that name is there already, the new one is called `<branch>-moved`. The thread goes on
there under a new number, such as `laptop:31`. Its agent starts a new session and is told what was said before. The thread here is
archived once `laptop` has everything, and says where it went. If the connection breaks before that, the thread here stays as it was.

`laptop` needs a harness of the same name. A thread can't move while it works, or if its commits and edits come to more than 96 MiB.
Bots and leads stay where they are.

`laptop` is whatever `ssh laptop` reaches, so keys, users, ports and trust stay in your `~/.ssh/config`, and viz opens no port of
its own. The name keeps to letters, digits, `-` and `_`. It needs a key that works without a password prompt, and over there `viz`
on the `PATH` with its daemon running. Both must be builds that speak the same protocol, or they say so.

## Theme

viz paints with a [Base16](https://github.com/tinted-theming/home) scheme, read from the `[theme]` table in `config.toml` when
a client starts:

```toml
[theme]
base00 = "#111112"  # background
base01 = "#1b1b1d"  # prompts and menus
# ... all sixteen, to base0F
```

Without the table it uses its own colours. Changing it never restarts the daemon. With Stylix and the Home Manager
module there is nothing to do: the table follows your scheme. `programs.viz.theme` sets another one, or `null` for viz's own.

## Herdr

Inside a [Herdr](https://herdr.dev) pane, the terminal workspace reports `working`, `blocked` or `idle` for the threads you
opened in it and their children, and lets go of the pane when it closes. There is nothing to set up.

## Leads and bots

Every project has a **lead**: one permanent thread that works in the project's folder and goes by the project's name. Ask it about the
project as a whole. It can look at every thread in the project, and it has work done by starting threads, which show under it.
Click the project's heading to open it. A project is the root of a Git repository, and is added when you first open viz there.

A **bot** is a thread of its own, with a name and a folder instead of a project. Make one with `viz bot new`, or with `/bot new`.

```sh
viz bot new ava --about "You look after the build."
viz timer add --thread ava --repeat morning "0 9 * * *" "What broke overnight?"
```

The folder is `$VIZ_STATE/bots/NAME`, a new Git repository with an `AGENTS.md` that says who the bot is. From then on the bot looks
after that file itself.

Both are ordinary threads otherwise: change the model or harness whenever you like. They can't be archived. `viz bot wipe ava` gives
it a fresh start: what was said stays above a line, to be read and searched, but the bot no longer has it in mind. `viz bot pause ava`
keeps timers, connections and other threads from waking it, and `--resume` ends that.

A thread that a lead or bot started wakes it when it finishes or asks something. Threads you start yourself never do.

### Discord

A bot or lead can be on Discord, each with a Discord app of its own. Open the app in the
[Discord Developer Portal](https://discord.com/developers/applications), enable Message Content Intent on the Bot page, and invite it to
your server with the [bot scope](https://docs.discord.com/developers/quick-start/getting-started). It needs to view the channels, read
their history, send messages and attach files. Name its token in the config, and say who you are:

```toml
[secrets]
ava-discord = "/run/secrets/ava"

[discord]
owner = "198273645091827364"
```

```sh
viz bot connect discord ava --secret ava-discord --channel 1319482207996870718
```

viz stores the name of the secret, never the token. Once the config has no secret of that name, the bot is no longer connected.
`viz bot list` says how each connection is. After a change in the portal, run `viz bot reconnect ava`.

It listens to you everywhere, and to anyone you add with `--user`. In a server it also needs `--channel`. Tags and replies always reach it.
So does what you write in a channel where it spoke recently. Every message goes straight in, even while it works. Bots hear each other
too, until twenty messages have passed without a person.

It answers with the same commands every thread has, wherever it is allowed to be:

| Command | Effect |
|---|---|
| `viz send discord:CHANNEL "Thanks @ben"` | Post there, and tag another bot by name |
| `viz send discord:CHANNEL/MESSAGE "On it" --attach report.pdf` | Reply to a message, with a file |
| `viz react discord:CHANNEL/MESSAGE 👍` | React to a message |
| `viz read discord:CHANNEL` | Read the latest messages there |
| `viz send ben "Can you check?"` | Write to another bot, a lead or a thread |

What it writes in its own thread is what you read in viz. Messages from and to elsewhere show there with who wrote them and where, and
open on Discord. Up to 10 files go with a message, 20 MiB each and 40 MiB together. Discord may allow less.

Quotes and channel history can hold strangers' words, and are marked as untrusted. Only give trusted people access to a bot that runs
commands on your machine. Discord has been tested against the local fake. Blood's TLS is still unaudited.

## Shell completions

The Nix package and Home Manager module install live tab completions for bash, zsh, fish and nushell automatically.
Without Nix, load the script for your shell:

```sh
# bash (~/.bashrc)
source <(viz completions bash)

# zsh (~/.zshrc, after compinit)
source <(viz completions zsh)

# fish (~/.config/fish/completions/viz.fish)
viz completions fish > ~/.config/fish/completions/viz.fish
```

```nu
# nushell (vendor autoload, runs after config.nu and chains onto any existing external completer)
mkdir ($nu.data-dir | path join vendor/autoload)
viz completions nushell | save -f ($nu.data-dir | path join vendor/autoload/viz.nu)
```

Completions query the running daemon with a short deadline and fall back to static commands, options and paths when nothing answers.

## Home Manager

Import `inputs.viz.homeModules.default` in your home configuration.

```nix
programs.viz = {
  enable = true;
  settings.harnesses.dsh = {
    name = "DeepSeek Harness"; # what viz shows; without it, `dsh`
    command = [ "dsh" "--profile" "acp" ];
    icon = "deepseek";
  };
};
```

This installs the CLI, sets `VIZ_STATE` and `VIZ_CONFIG`, and runs `viz.service` at login.
Set `programs.viz.server.enable = false` to start the daemon yourself. The defaults use
`$XDG_STATE_HOME/viz` and `$XDG_CONFIG_HOME/viz/config.toml`. On systems with ephemeral homes,
persist the new state directory. List secret files under `settings.secrets`.

Use top-level `settings.harnesses` with an argument list for each command. Start with a fresh database.

## Logs

`viz daemon logs` prints the last 50 daemon log entries. Use `viz daemon logs 22 --last 200` for the most
recent 200 entries about thread 22. Reading logs by number works while the daemon is down. Looking up a bot
name requires a running daemon. Logs include errors, turn starts and stops, and harness activity. Prompts and
answers stay out of the log.

The lines are JSON in `$VIZ_STATE/logs/daemon.jsonl`, kept to about 32 MB in all. Those of `info` and above also go to stderr, so
`journalctl --user -u viz` has them. `VIZ_LOG` picks what is logged: `info,viz=debug` is the default, and `warn,viz.turn=trace`
would be only problems, and everything about turns. The parts are `viz.daemon`, `viz.turn`, `viz.harness`, `viz.git`,
`viz.machine` and `viz.bot`.

## Preview and test

A scene is a small world written down as JSON, and what happens in it. `world` is what is there to begin with: repositories,
harnesses, other machines, threads, bots, limits, and what the agent does for each prompt. `steps` are what a person does and
what goes on around them. `stage` plays the same steps in the real terminal and desktop clients, against a
real daemon in memory, so it touches no files, network or running viz.

```sh
just stage test scenes                                          # every scene in both clients
just stage test scenes/working.json --surface tui --theme light
just stage capture scenes out                                   # a PNG at every shot + manifest.json, in out/SCENE/CLIENT/
just stage watch scenes/working.json --out out                  # numbered PNG after every step + manifest.json
just tour                                                       # watch scenes/working.json play out live in a desktop window
just stage preview scenes/working.json --surface desktop        # play it in a window, and carry on from there
just stage preview scenes/working.json --surface tui
```

After every step `stage` waits until everything rests. The scene fails if the layout has a fault, a control has no name, an error
shows that `expect_error` didn't announce, or the client knows something else than the daemon does. `-` reads a scene from stdin.

```json
{
  "world": {
    "repos": [{ "path": "/projects/atlas", "files": { "README.md": "# Atlas\n" } }],
    "scenarios": { "Say hello.": { "steps": [{ "step": "chunk", "text": "Hello!" }, { "step": "finish" }] } }
  },
  "steps": [
    { "do": "type", "text": "Say hello." },
    { "do": "key", "key": "Enter" },
    { "do": "see", "text": "Hello!" },
    { "do": "resize", "w": 80, "h": 24, "only": "tui" },
    { "do": "shot", "name": "hello" }
  ]
}
```

Time stands still but for `wait`, and an agent stops at a `pause` until `resume`. A step with `only` is for one client.
`src/scene/scene.blood` lists the rest.

For subprocess tests, set a harness command to `["/path/to/target/bin/harness", "--scenario", "showcase"]`.
Other scenarios are `tools`, `streaming`, `questions`, `background` and `error`. Use `--scenario-file path.json`
for a custom turn. For example, this file streams two chunks. See `pkg/acp/scenario.blood` for all steps.

```json
{"steps":[{"step":"chunk","text":"First "},{"step":"pause"},{"step":"chunk","text":"second."},{"step":"finish"}]}
```

A question waits for its matching response. Every script ends with exactly one `finish` or `fail`.
Scenario mode simulates commands. The integration harness without a scenario can execute shell commands from prompts,
so use it only in isolated tests.

Run `just gate` in the dev shell, or `just gate-deep` for sanitizers and more seeds.
It needs no credentials. `just gate-deep` also asks the real Discord if the main checkout has a `.discord-test/`, which Git ignores,
with the tokens of two test bots in `ava.token` and `ben.token`, and in `channel` the id of a channel both can write in. The [Discord library](pkg/discord/README.md) also provides an in-memory client.
