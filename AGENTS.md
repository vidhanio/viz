# viz

A persistent terminal workspace for coding agents, for one person. Open a directory, run several agents in it and on other
machines, leave, come back, and carry on where they are. Bots are the same threads, and read like a chat. It is all
Blood, with no accounts and no central hub.

## How it fits together

- **The daemon** (`src/daemon`) owns everything: threads, SQLite, Git, timers, the agents' processes. `src/workspace` decides every
  request as plain values, without I/O.
- **Clients** (`src/screen` in the terminal, `src/desktop` as a native Blood desktop app, `src/command` in a shell) only ask it. What any client shares is in `src/session`.
- **Agents** all speak ACP. Only `src/bridge` knows how they differ.
- **Other machines** run their own daemon, reached over `ssh`. A thread belongs to the machine it runs on. Disconnected machines appear offline and their threads stay hidden until they reconnect.
- **Stage** (`src/stage`) plays the scenes in `scenes/` in the real clients, against a daemon in memory. `src/scene` is their format, and what a client offers it.
- `pkg/` holds libraries that know nothing of viz.

## Client controls

- Enter and `viz send` steer a running agent. Alt+Enter and `viz send --queue` queue a separate turn.
- Use `@` to attach a file or Ctrl+V to paste text or an image. In the shell, repeat `--attach PATH` for multiple files.
- Esc leaves a question for later. Alt+Q returns to the question, as does Tab on desktop. Ctrl+D declines.
- In the terminal, Alt+B moves to projects, Alt+T to conversation actions and Alt+R to thread details. Use ↑ ↓ and Enter.
- Ctrl+G opens Git. In the terminal, type to filter files. Alt+S switches diff layouts, Alt+A toggles the full diff,
  Alt+X removes the worktree and Alt+F toggles full width.
- Drag to select text and press Ctrl+C to copy. Shift-click extends a selection if the client receives the click.
  On desktop, right-click a message or sidebar row for actions on the message, thread, bot or lead.

## Dev loop

1. New to Blood? `blood guide list`, then `language`, `style` and `traps`.
2. Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`.
3. `blood check`, then `blood test path/to/foo_tests.blood -k TEXT` for the tests nearby (targeting the file is ~2× faster than `blood test viz -k TEXT`). **Test a promise at the lowest place that can break it. If the promise
   is about parts working together, tell a story.** Every feature needs a story. `foo_tests.blood` sits beside `foo.blood` and needs no
   more of viz than it does; whole-viz stories are in `src/daemon/stories/`, `src/screen/stories/`, and `src/desktop/stories/`.
4. `just stage test scenes` plays every scene in `scenes/` in both clients, against a real daemon in memory. To look at your work:
   `just stage capture scenes/working.json out` writes a PNG at every `shot` plus `manifest.json`, `just tour` plays a scene live step by step in a window (or writes every step with `--out out`), and `just desktop` or `just tui preview scenes/working.json --surface tui`
   opens one to try. Write a new scene as JSON; `src/scene/scene.blood` says what it may hold.
5. `just gate` before every commit: every line must say `ok`. Use `just gate-deep` for changes to tasks, processes or storage.

## Principles

- **No legacy hatches.** This project is pre-1.0: make clean breaks, delete obsolete code/config/schemas outright, and never keep backwards-compatibility shims, deprecated fallbacks, or parallel old/new paths.
- **Shift left.** Fix architectural root causes instead of patching symptoms, and use Blood's built-in `std` and `pkg/` libraries instead of hand-rolling helpers or bash scripts.
- Never touch `~/.local/state/viz` or a running viz.

## Read when you need it

- [README.md](README.md): how it is used and configured.
