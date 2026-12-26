# viz

A persistent terminal workspace for coding agents, for one person. Open a directory, run several agents in it and on other
machines, leave, come back, and carry on where they are. Bots are the same threads, and read like a chat. It is all
Blood, with no accounts and no central hub.

## How it fits together

- **The daemon** (`src/daemon`) owns everything: threads, SQLite, Git, timers, the agents' processes. `src/workspace` decides every
  request as plain values, without I/O.
- **Clients** (`src/screen` in the terminal, `src/command` in a shell) only ask it. What any client would share is in `src/session`.
- **Agents** all speak ACP. Only `src/bridge` knows how they differ.
- **Other machines** run their own daemon, reached over `ssh`. A thread belongs to the machine it runs on.
- `pkg/` holds libraries that know nothing of viz.

## Dev loop

1. Read the note below that fits the task. New to Blood? `blood guide list`, then `language`, `style` and `traps`.
2. Look for a library before writing a helper: `blood map --sig 'std.*word*'`, `blood guide packages`.
3. `blood check`, then `blood test -k TEXT` for the tests nearby. **Zero unit tests — only end-to-end tests in Blood.** Every behaviour is tested through a real user/system boundary (CLI, TUI, daemon, machines, Discord, SSH, tmux).
4. `tools/tui` opens a private viz to try, and `tools/tui --capture 140 34 C-p` prints a frame of it.
5. `tools/gate` before every commit: every line must say `ok`. Add `--deep` for changes to tasks, processes or storage.

Never touch `~/.local/state/viz` or a running viz.

## Read when you need it

| Note | When |
|---|---|
| [notes/code.md](notes/code.md) | Changing code: the rules, how requests and machines work, what is already built |
| [notes/testing.md](notes/testing.md) | Writing a test, or the gate fails: fakes, proofs, real terminals, `ssh` and Discord |
| [notes/blood.md](notes/blood.md) | Blood refuses something or acts strangely: pitfalls by topic |
| [PLAN.md](PLAN.md) | Why it is built this way, what the owner decided, and what's next |
| [README.md](README.md) | How it is used and configured |

Something new to remember goes in the note it fits, not here. Delete what stops being true.
