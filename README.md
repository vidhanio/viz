# viz

viz runs persistent ACP threads on one or more configured environments. Threads can delegate tasks locally or to another server; each environment runs its own harnesses and stores its own history.

- Server: Rust, Tokio, and SQLite via Toasty. Server and Rust clients share their Serde wire types.
- Clients: Rust (desktop app on [Rune](https://github.com/anomalyco/rune); terminal client on [Ratatui](https://ratatui.rs) and crossterm).
- One binary, `viz`: `viz server`, `viz desktop`, `viz tui` (the default), and one-shot commands.

Status: early.

## Run

```sh
mkdir -p ~/.config/viz
cp config.example.toml ~/.config/viz/config.toml
# Enable the ACP harness you want in config.toml.
nix run .#viz -- server
# In another terminal, open the desktop app:
nix run .#viz -- desktop
# Or work from a terminal in a project directory:
nix run .#viz
```

One file configures everything: see [`config.example.toml`](config.example.toml). `viz server` reads `[server]`; every client reads the shared `[client]`, and `viz desktop` also reads `[desktop]`. Override the path with `--config` or `VIZ_CONFIG`.

Clients default to a private Unix socket. To connect across hosts, configure an OpenSSH destination; the remote runs `viz server stdio`. Link peer environments in both directions in their server configs.

The server runs in the foreground, supports `Type=notify`, and shuts down on SIGTERM. A systemd socket activation unit can pass in one Unix listener with mode `0600`. Otherwise, the server binds and secures its socket itself. Configuration changes take effect on restart.

With Home Manager, import `inputs.viz.homeModules.default`. On a headless machine, use the `headless` package, which leaves out the desktop app. Set `programs.viz.enable = true` and translate the example into `programs.viz.settings`. See [`nix/home-module.nix`](nix/home-module.nix) for the module's options and examples.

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

Type `/` for commands, `@` to reference files, and `$` to reference the harness's skills. Commands cover threads (`/new`, `/resume`, `/search`, `/fork`, `/continue`, `/settle`, `/archive`, `/delete`), subagents (`/agents`, `/parent`, `/cancel`), where and how a thread runs (`/harness`, `/model`, `/thinking`, `/access`, `/settings`, `/worktree`), and the session (`/name`, `/session`, `/diff`, `/copy`, `/hotkeys`, `/quit`); the harness's own commands follow. A running thread keeps its harness, so `/harness` continues it as a fork; `/worktree` moves an idle thread, and `viz tui -w` starts new threads in a new worktree. While a turn runs, Enter queues the next message and Alt+Enter interrupts the turn to send it now. Ctrl+G edits the prompt in `$VISUAL` or `$EDITOR`, and prompt history persists in `$XDG_STATE_HOME/viz/tui-history.jsonl`. The footer shows the checkout's branch and uncommitted line counts. Output goes to the terminal's own scrollback, with trimmed entries fetched over the content channel when small enough so tool output shows its real ending.

The TUI reports its state — and active subagents as child records — with [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status) (working, blocked on a permission or question, done, error) and OSC 9;4 progress. It also sets the title (OSC 2) and working directory (OSC 7, local servers only), marks prompts for jumping (OSC 133), copies with OSC 52, and sends OSC 9 notifications while unfocused. It uses the kitty keyboard protocol, bracketed paste, focus reports, and synchronized output where the terminal supports them.

## Client diagnostics

The CLI and desktop write warnings to stderr by default; the TUI does so only when stderr is redirected. Use `RUST_LOG` to
enable connection diagnostics without changing command output:

```sh
RUST_LOG=viz_client=debug nix run .#viz -- status
RUST_LOG=viz_desktop=debug,viz_client=debug nix run .#viz -- desktop
```
