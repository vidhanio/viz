# viz

viz runs persistent ACP threads on one or more configured environments. Threads can delegate tasks locally or to another server; each environment runs its own harnesses and stores its own history.

- Server: Rust, Tokio, and SQLite via Toasty. Server and Rust clients share their Serde wire types.
- Clients: Rust (desktop app on [Rune](https://github.com/anomalyco/rune); terminal client on [Ratatui](https://ratatui.rs) and crossterm).

Status: early.

## Run

```sh
mkdir -p ~/.config/viz
cp config.example.toml ~/.config/viz/config.toml
# Enable the ACP harness you want in config.toml.
nix run .#server
# In another terminal, open the desktop app:
nix run .#desktop
# Or work from a terminal in a project directory:
nix run .#viz
```

One file configures everything: see [`config.example.toml`](config.example.toml). The server reads `[server]`; the desktop and CLI read the shared `[client]`, and the desktop also reads `[desktop]`; override the path with `VIZ_SERVER_CONFIG`, `VIZ_DESKTOP_CONFIG`, or `VIZ_CLI_CONFIG`.

Clients default to a private Unix socket. To connect across hosts, configure an OpenSSH destination. Link peer environments in both directions in their server configs.

The server runs in the foreground, supports `Type=notify`, and shuts down on SIGTERM. A systemd socket activation unit can pass in one Unix listener with mode `0600`. Otherwise, the server binds and secures its socket itself. Configuration changes take effect on restart.

With Home Manager, import `inputs.viz.homeModules.default`. Set `programs.viz.enable = true` and translate the example into `programs.viz.settings`. See [`nix/home-module.nix`](nix/home-module.nix) for the module's options and examples.

## Terminal client

`viz` in a terminal opens a coding-agent TUI on one thread at a time. New threads run in the registered project containing the current directory; on a local server, an unregistered directory (or its enclosing Git checkout) is registered on the first prompt. The thread keeps running on the server when you leave.

```sh
viz                     # new thread here
viz "fix the build"     # new thread with a first prompt
viz -c                  # continue the most recent thread here
viz -r                  # choose a thread
viz --thread thr_…      # open a thread
viz -p "summarize"      # print mode: send, print the answer, exit
git diff | viz -p "review this"
```

Type `/` for commands (`/new`, `/resume`, `/model`, `/thinking`, `/access`, `/name`, `/session`, `/fork`, `/copy`, `/hotkeys`, `/quit`, and the harness's own) and `@` to reference files. While a turn runs, Enter queues the next message and Alt+Enter interrupts the turn to send it now. Output goes to the terminal's own scrollback.

The TUI reports its state with [OSC 7501](https://www.superlogical.com/rex/docs/build/program-status) (working, blocked on a permission or question, done, error) and OSC 9;4 progress. It also sets the title (OSC 2) and working directory (OSC 7, local servers only), marks prompts for jumping (OSC 133), copies with OSC 52, and sends OSC 9 notifications while unfocused. It uses the kitty keyboard protocol, bracketed paste, focus reports, and synchronized output where the terminal supports them.

## Client diagnostics

The CLI and desktop write warnings to stderr by default; the TUI does so only when stderr is redirected. Use `RUST_LOG` to
enable connection diagnostics without changing command output:

```sh
RUST_LOG=viz_client=debug nix run .#viz -- status
RUST_LOG=viz_desktop=debug,viz_client=debug nix run .#desktop
```
