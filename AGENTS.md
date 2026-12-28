# viz

A persistent terminal workspace for coding agents, for one person. Open a directory, run several agents in it and on other
machines, leave, come back, and carry on where they are. Bots are the same threads, and read like a chat. It is all
Blood, with no accounts and no central hub.

## How it fits together

- **The daemon** (`src/daemon`) owns everything: threads, SQLite, Git, timers, the agents' processes. `src/workspace` decides every
  request as plain values, without I/O.
- **Clients** (`src/screen` in the terminal, `src/desktop` as a native Blood desktop app, `src/command` in a shell) only ask it. What any client shares is in `src/session`.
- **Agents** all speak ACP. Only `src/bridge` knows how they differ.
- **Other machines** run their own daemon, reached over `ssh`. A thread belongs to the machine it runs on.
- `pkg/` holds libraries that know nothing of viz.

## Dev loop

1. New to Blood? `blood guide list`, then `language`, `style` and `traps`.
2. Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`.
3. `blood check`, then `blood test -k TEXT` for the tests nearby. **Test a promise at the lowest place that can break it. If the promise
   is about parts working together, tell a story.** Every feature needs a story. `foo_tests.blood` sits beside `foo.blood` and needs no
   more of viz than it does; whole-viz stories are in `src/daemon/stories/`, `src/screen/stories/`, and `src/desktop/stories/`.
4. `just tui` opens a private TUI demo (`just tui --capture 140 34 C-p` prints a frame), and `just desktop` opens a private desktop demo (`just desktop --headless-daemon --headless-render out.png` renders a PNG).
5. `just gate` before every commit: every line must say `ok`. Use `just gate-deep` for changes to tasks, processes or storage.

Never touch `~/.local/state/viz` or a running viz.

## Read when you need it

- [README.md](README.md): how it is used and configured.
