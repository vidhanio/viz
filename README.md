# viz

viz runs persistent ACP threads on one or more configured environments. Threads can delegate tasks locally or to another server; each environment runs its own harnesses and stores its own history.

- Server: Rust, Tokio, and SQLite via SQLx. Server and Rust clients share their Serde wire types.
- Clients: Rust terminal client on [Ratatui](https://ratatui.rs) and crossterm, plus the `viz` CLI. The desktop app is not part of this release.
- One binary, `viz`: `viz server`, `viz tui` (the default), and one-shot commands.

Status: early.

## Features

### Harnesses

- Runs any [ACP](https://agentclientprotocol.com) agent as a harness (Claude Code, Codex, Oh My Pi, or your own command). Harnesses are trusted processes that run under the server's account and own their model credentials; viz adds no sandbox of its own.
- Several harnesses can be configured at once, with a server default, per-project defaults, and a per-thread choice. Model and thinking level come from what the harness reports, and its other options are editable per thread.

### Threads

- Persistent threads that keep running on the server when every client disconnects. Each has canonical history and run records.
- Sending while a turn runs steers it: the turn stops and the new message runs next.
- Rich transcripts: streamed markdown, tool calls with structured payloads (file operations, searches, terminals with exit status), diffs, plans, and links between threads.
- Questions from the harness arrive as requests you answer from any client. Repeated and stale answers are handled.
- Full-text search across every thread's transcript.
- Attachments (including images with thumbnails) and saved drafts that persist on the server.
- Projectless threads get a private scratch folder, which can later be promoted into a project.
- Titles come from the harness or the latest prompt, and can be regenerated or set by hand.

### Triage

- Each thread has a standing: open or settled. Settled threads reopen on new input or agent activity.
- Threads can be archived or marked read or unread. Every change returns the prior state so it can be restored.
- Unread and attention state (working, blocked on a question, done, error) is shared across clients.

### Projects, checkouts, and Git

- Register existing directories as projects. Projects have icons, ordering, extra directories, and archiving.
- Per-project defaults for harness, model, options, base branch, branch prefix, and whether new threads run in the local checkout or in a fresh worktree.
- Create, reuse, move between, and remove Git worktrees; an idle thread can move between the project checkout and a worktree while its conversation continues.
- Live Git status and changed files with line counts, branch listing, and file search for `@` references. Any regular file can be previewed.

### Delegation and peers

- A thread can delegate a self-contained task to a child thread, optionally in a new worktree or on another environment. Nothing is pushed into the parent: it waits on or lists its child threads by thread ID to read results, sees when a child is waiting on a question, and answers it wherever the child runs. A parent can cancel its subagents by thread ID.
- Environments link to peers over the owner’s tailnet. A task can run on another environment, which owns its own harnesses, state, and history; progress and results flow back and survive reconnects.
- Agents drive viz through the `viz` CLI from their shell tool. The server sets `VIZ_THREAD` (and `VIZ_CONFIG` when it was started with an explicit config) in every harness process, so `viz agent spawn | list` default to the calling thread as parent, `viz remind add` to the calling bot, and every command reaches the daemon that ran the harness. Each new harness session gets a short viz system prompt (its thread ID and where to find `viz --help`): over ACP (`session/new` `systemPrompt`) when the harness advertises `sessionCapabilities.systemPrompt`, otherwise ahead of the session's first prompt.
- A thread's settings (model, thinking level, access, and other harness options) are one value that can change at any time, even mid-turn (`viz thread launch | set` and `viz agent spawn` take `--model`, `--thinking`, `--access full|read-only`); before every prompt viz selects them on the harness session, so a change applies from the next turn. Access replaces permission prompts: full access selects the harness's full-access mode and allows every request, read-only selects its read-only mode and rejects anything but reads.

### Clients

- **Terminal**: see below.
- **CLI**: everything the clients do, for scripts and agents. `viz send` pipes a prompt and stdin to a thread and prints the answer; `viz thread new | list | show | read | send | wait | stop | update | archive | unarchive | delete | move | configure | search | draft | answer | retry-setup` works with any thread; `viz project add | list | rename | remove | branches | worktrees | remove-worktree | status | diff | files` reads projects with or without threads; `viz harness list | options` and `viz env list` show the catalog; `viz status` and `viz config` show connection details. Every command takes `--json` (snake_case) and `--on <environment>`; starts take `--key` so a retry never runs twice; waits end in one outcome (completed, failed, cancelled, interrupted, question, timed out, not found, unreachable) with its own exit status (`viz --help`).
- **Shell completions** are dynamic for bash, zsh, fish, elvish, PowerShell, and Nushell: `viz completions <shell>` prints the registration script (`COMPLETE=<shell> viz` emits it directly). The Nix package installs bash/fish/zsh completion scripts and a Nushell autoload module.
- Clients keep a disposable replica rebuilt from the server, and reconnect with backoff and replay after a dropped connection or server restart.

### Server and operations

- One SQLite database per environment with a fresh v5 schema. Pre-v5 state directories are not migrated; viz refuses to start on an old `viz.sqlite` and asks you to move or delete it.
- Local clients use a private `0600` Unix socket, and remote clients use mutually admitted tailnet TCP. The server supports systemd socket activation and `Type=notify`, and shuts down cleanly on SIGTERM.
- A Nix flake with a Home Manager module.
- Secrets in the config are read from a file or from the environment.

## Run

```sh
mkdir -p ~/.config/viz
cp config.example.toml ~/.config/viz/config.toml
# Enable the ACP harness you want in config.toml.
nix run .#viz -- server
# In another terminal, work from a project directory:
nix run .#viz
```

One file configures everything: see [`config.example.toml`](config.example.toml). `viz server` reads `[server]`; every client reads the shared `[client]`, including the terminal client's base16 theme. Override the path with `--config` or `VIZ_CONFIG`.

Clients default to a private Unix socket. For remote access enable `[server.tailnet]` on the destination and set `endpoint = "tailnet://hostname"` under `[environments.<name>]` on the caller. Both machines must run tailscaled as distinct untagged nodes belonging to the same user. See [config.example.toml](config.example.toml).

The server runs in the foreground, supports `Type=notify`, and shuts down on SIGTERM. A systemd socket activation unit can pass in one Unix listener with mode `0600`. Otherwise, the server binds and secures its socket itself. Configuration changes take effect on restart.

With Home Manager, import `inputs.viz.homeModules.default`. Set `programs.viz.enable = true` and translate the example into `programs.viz.settings`. See [`nix/home-module.nix`](nix/home-module.nix) for the module's options and examples.

## Terminal client

`viz` (or `viz tui`) in a terminal opens a coding-agent TUI on one thread at a time. New threads run in the registered project containing the current directory; on a local server, an unregistered directory (or its enclosing Git checkout) is registered on the first prompt. The thread keeps running on the server when you leave.

```sh
viz                         # new thread here
viz tui "fix the build"     # new thread with a first prompt
viz tui -c                  # continue the most recent thread here
viz tui -r                  # choose a thread
viz tui --thread thr_…      # open a thread
viz send "summarize"        # send, print the answer, exit
git diff | viz send -c "review this"
```

Type `/` for commands, `@` to reference files, and `$` to reference the harness's skills. Commands cover threads (`/new`, `/resume`, `/search`, `/continue`, `/settle`, `/archive`, `/delete`), subagents (`/agents`, `/parent`, `/cancel`), where and how a thread runs (`/harness`, `/model`, `/thinking`, `/settings`, `/worktree`), and the session (`/name`, `/session`, `/diff`, `/copy`, `/hotkeys`, `/quit`); the harness's own commands follow. A thread keeps the harness it launched with, so `/harness` applies to new threads; `/worktree` moves an idle thread, and `viz tui -w` starts new threads in a new worktree. While a turn runs, Enter steers it: the turn stops and the message runs next. Ctrl+G edits the prompt in `$VISUAL` or `$EDITOR`, and prompt history persists in `$XDG_STATE_HOME/viz/tui-history.jsonl`. The footer shows the checkout's branch and uncommitted line counts, and `/diff` prints the staged and unstaged patches. Opening a thread loads its whole history. Unsent text is saved as the thread's server draft. Where the terminal reports its background and renders true color, prompts and tool calls sit on panels tinted from it (green when a tool succeeds, red when it fails). Output goes to the terminal's own scrollback, with trimmed entries fetched over the content channel when small enough so tool output shows its real ending.

The TUI reports its state — and active subagents as child records — with [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status) (working, blocked on a question, done, error) and OSC 9;4 progress. It also sets the title (OSC 2) and working directory (OSC 7, local servers only), marks prompts for jumping (OSC 133), copies with OSC 52, and sends OSC 9 notifications while unfocused. It uses the kitty keyboard protocol, bracketed paste, focus reports, and synchronized output where the terminal supports them.

## Client diagnostics

The CLI writes warnings to stderr by default; the TUI does so only when stderr is redirected. Use `RUST_LOG` to
enable connection diagnostics without changing command output:

```sh
RUST_LOG=viz_client=debug nix run .#viz -- thread list
```
